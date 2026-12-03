use crate::{Config, config};
use anyhow::{Context, Result, ensure};
use bruh_compute::client::GuestComputer;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::{
    Connector,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

/// The gateway routes each WebSocket session to one actor. A session carries
/// one HTTP/2 connection to the actor's `GuestService`; a lost session fails
/// its in-flight calls (whose processes the guest then kills) and the next
/// call opens a new one. Nothing is replayed.
async fn request(
    config: &Config,
    actor: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let secret = config::token(&config.sandbox_token_file).await?;
    ensure!(
        secret.len() >= 32,
        "sandbox token must contain at least 32 characters"
    );
    ensure!(
        secret != config::token(&config.api_token_file).await?,
        "sandbox token must differ from API credential"
    );
    let mut url = url::Url::parse(&config.gateway_url)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| anyhow::anyhow!("invalid WebSocket endpoint"))?;
    url.set_path("/bruh/v1/session");
    let mut request = url.as_str().into_client_request()?;
    let mut auth =
        format!("Bearer {secret}").parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()?;
    auth.set_sensitive(true);
    request.headers_mut().insert("authorization", auth);
    request.headers_mut().insert(
        "ate-target-actor",
        format!("{}/{actor}", config.atespace).parse()?,
    );
    Ok(request)
}

/// Opens one WebSocket session and returns the byte stream it carries.
#[async_trait::async_trait]
pub(crate) trait Sessions: Send + Sync + 'static {
    async fn open(&self) -> Result<tokio::io::DuplexStream>;
}

struct Gateway {
    config: Config,
    actor: String,
    uid: Option<String>,
}
#[async_trait::async_trait]
impl Sessions for Gateway {
    async fn open(&self) -> Result<tokio::io::DuplexStream> {
        open(&self.config, &self.actor, self.uid.as_deref()).await
    }
}

/// A channel whose every connection is a fresh WebSocket session.
pub(crate) fn channel(sessions: Arc<dyn Sessions>) -> bruh_sandbox_api::client::Channel {
    bruh_sandbox_api::client::Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let sessions = sessions.clone();
        async move {
            sessions
                .open()
                .await
                .map(hyper_util::rt::TokioIo::new)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })
        }
    }))
}

/// One persistent connection to the actor's guest, checked now.
pub(crate) async fn connect(config: &Config, actor: &str) -> Result<GuestComputer> {
    let sessions = Arc::new(Gateway {
        config: config.clone(),
        actor: actor.into(),
        uid: None,
    });
    let computer = GuestComputer::new(channel(sessions).guest_service());
    computer.check().await?;
    Ok(computer)
}

async fn open(config: &Config, actor: &str, uid: Option<&str>) -> Result<tokio::io::DuplexStream> {
    let mut request = request(config, actor).await?;
    if let Some(uid) = uid {
        request.headers_mut().insert("bruh-actor-uid", uid.parse()?);
    }
    let connector = Some(Connector::Rustls(Arc::new(tls(config).await?)));
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(64 * 1024))
        .max_frame_size(Some(64 * 1024));
    let (socket, _) = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(ws_config),
            false,
            connector,
        ),
    )
    .await
    .context("sandbox gateway connection timed out")??;
    Ok(session(socket))
}

async fn tls(config: &Config) -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = &config.ca_file {
        let pem = tokio::fs::read(path).await?;
        for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
            roots.add(cert?)?;
        }
    }
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth())
}

#[async_trait::async_trait]
pub(crate) trait Quiescence: Send + Sync {
    async fn ensure_idle(&self, config: &Config, actor: &str) -> Result<()>;
    async fn acquire(&self, config: &Config, actor: &str, uid: &str, nonce: &str) -> Result<()>;
    async fn release(&self, config: &Config, actor: &str, uid: &str, nonce: &str) -> Result<()>;
}
pub(crate) struct Checkpoints;
#[async_trait::async_trait]
impl Quiescence for Checkpoints {
    async fn acquire(&self, config: &Config, actor: &str, uid: &str, nonce: &str) -> Result<()> {
        // A just-completed operation may still be draining its close at the
        // server. Briefly retry busy admission, never a submitted operation.
        for attempt in 0..5 {
            let status = checkpoint(config, actor, uid, nonce, reqwest::Method::POST).await?;
            if status == reqwest::StatusCode::NO_CONTENT {
                return Ok(());
            }
            if status == reqwest::StatusCode::CONFLICT && attempt < 4 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            anyhow::bail!(
                "checkpoint admission refused (HTTP {status}); active operations or another checkpoint must finish; connected snapshots require a current bruh-sandbox-guestd and its projected actor UID"
            );
        }
        unreachable!()
    }
    async fn release(&self, config: &Config, actor: &str, uid: &str, nonce: &str) -> Result<()> {
        let status = checkpoint(config, actor, uid, nonce, reqwest::Method::DELETE).await?;
        ensure!(
            status == reqwest::StatusCode::NO_CONTENT,
            "checkpoint release refused (HTTP {status})"
        );
        Ok(())
    }
    async fn ensure_idle(&self, config: &Config, actor: &str) -> Result<()> {
        let request = request(config, actor).await?;
        let url = format!("{}/bruh/v1/idle", config.gateway_url.trim_end_matches('/'));
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(tls(config).await?)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        let response = client
            .get(url)
            .header("authorization", request.headers()["authorization"].clone())
            .header(
                "ate-target-actor",
                request.headers()["ate-target-actor"].clone(),
            )
            .send()
            .await?;
        ensure!(
            response.status() == reqwest::StatusCode::NO_CONTENT,
            "source execution service is not quiescent (HTTP {}); disconnect all clients and let accepted work/request handles finish before snapshotting",
            response.status()
        );
        Ok(())
    }
}

async fn checkpoint(
    config: &Config,
    actor: &str,
    uid: &str,
    nonce: &str,
    method: reqwest::Method,
) -> Result<reqwest::StatusCode> {
    let request = request(config, actor).await?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls(config).await?)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    Ok(client
        .request(
            method,
            format!(
                "{}/bruh/v1/checkpoint/{nonce}",
                config.gateway_url.trim_end_matches('/')
            ),
        )
        .header("authorization", request.headers()["authorization"].clone())
        .header(
            "ate-target-actor",
            request.headers()["ate-target-actor"].clone(),
        )
        .header("bruh-actor-uid", uid)
        .send()
        .await?
        .status())
}

mod scoped;
pub(crate) use scoped::connect as connect_scoped;

/// Bounds each WebSocket send and each write into the local pipe.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Relays a session's binary messages to and from the returned byte stream.
/// Either side ending closes the other; the guest then cancels the session's
/// calls.
fn session<S>(mut socket: tokio_tungstenite::WebSocketStream<S>) -> tokio::io::DuplexStream
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (client, mut pipe) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut buffer = [0; 64 * 1024];
        loop {
            let result: Result<()> = async {
                tokio::select! {
                    read = pipe.read(&mut buffer) => {
                        let n = read?;
                        ensure!(n != 0, "client closed");
                        tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Binary(buffer[..n].to_vec().into()))).await??;
                    }
                    message = socket.next() => match message.context("gateway closed")?? {
                        Message::Binary(bytes) => { tokio::time::timeout(SEND_TIMEOUT, pipe.write_all(&bytes)).await??; }
                        Message::Ping(bytes) => { tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(bytes))).await??; }
                        Message::Pong(_) => {}
                        _ => anyhow::bail!("unsupported gateway message"),
                    }
                }
                Ok(())
            }.await;
            if result.is_err() {
                break;
            }
        }
        // Dropping the socket closes the session.
        let _ = tokio::time::timeout(SEND_TIMEOUT, socket.close(None)).await;
    });
    client
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;
