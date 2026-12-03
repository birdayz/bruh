//! Authenticated WebSocket carrier for `GuestService` (HTTP/2 over binary
//! messages), for Substrate. TLS/actor routing terminate at the trusted
//! ingress. Never accept the control-plane bearer token here; use a distinct
//! execution-only credential.
//!
//! The drain fence here is the HTTP checkpoint routes, not GuestService
//! `Hold`/`Release` (which sessions answer with `unimplemented`): the fence
//! must be identity-aware (`bruh-actor-uid`) and fence whole sessions, which a
//! call carried inside one cannot express. Both share the guest's call gate.
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use std::{path::PathBuf, sync::Arc};

#[path = "checkpoint.rs"]
mod checkpoint;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
};

/// Bounds each WebSocket send and each write into a session's connection.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Clone)]
struct Access {
    token: Arc<String>,
    capacity: Arc<Semaphore>,
    checkpoint: Arc<checkpoint::Gate>,
    calls: Arc<crate::guest::Gate>,
    service: crate::guest::Service,
}
impl Access {
    fn new(token: String, identity: Option<PathBuf>) -> Self {
        let calls = crate::guest::Gate::new();
        Self {
            token: Arc::new(token),
            capacity: Arc::new(Semaphore::new(16)),
            checkpoint: Arc::new(checkpoint::Gate::new(identity)),
            service: crate::guest::Guest::without_fence(calls.clone()).service(),
            calls,
        }
    }
}
/// Build the network service. The caller chooses an explicit bind address and
/// owns graceful shutdown. Tokens never appear in paths, logs or error messages.
pub fn router(token: String) -> Result<Router> {
    router_with_identity(token, None)
}
/// The identity file must be a read-only projection refreshed by the runtime on
/// every restore, never a file captured in the sandbox's writable filesystem.
pub fn router_with_identity(token: String, identity: Option<PathBuf>) -> Result<Router> {
    ensure!(
        identity.as_ref().is_none_or(|p| p.is_absolute()),
        "actor UID file must be absolute"
    );
    ensure!(
        (32..=8192).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
        "sandbox network token must be 32..8192 printable ASCII characters"
    );
    Ok(Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/bruh/v1/session", get(session))
        .route("/bruh/v1/idle", get(idle))
        .route("/bruh/v1/checkpoint", get(checkpoint::status))
        .route(
            "/bruh/v1/checkpoint/{id}",
            post(checkpoint::acquire).delete(checkpoint::release),
        )
        .with_state(Access::new(token, identity)))
}
fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(value) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    if value.len() != expected.len() {
        return false;
    }
    value
        .bytes()
        .zip(expected.bytes())
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}
// A preflight, not a distributed lock: operators must serialize new connections
// with checkpointing. This catches retained request handles and other clients.
async fn idle(State(access): State<Access>, headers: HeaderMap) -> StatusCode {
    if !authorized(&headers, &access.token) {
        return StatusCode::UNAUTHORIZED;
    }
    access
        .checkpoint
        .idle(&headers, &access.capacity, &access.calls)
        .await
}
async fn session(
    State(access): State<Access>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !authorized(&headers, &access.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let permit = match access
        .checkpoint
        .admit(&headers, &access.capacity, &access.calls)
        .await
    {
        Ok(permit) => permit,
        Err(status) => return status.into_response(),
    };
    upgrade
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let (connection, carrier) = tokio::io::duplex(64 * 1024);
            // Either side ending closes its half of the duplex. The session's
            // calls keep counting on the call gate until their cleanup is done;
            // idle and checkpoint admission check both.
            let _ = tokio::join!(
                crate::guest::serve_connection(connection, access.service.clone()),
                relay(socket, carrier)
            );
        })
        .into_response()
}
async fn relay(mut socket: WebSocket, mut pipe: tokio::io::DuplexStream) -> Result<()> {
    let mut bytes = [0; 64 * 1024];
    loop {
        tokio::select! {
            read = pipe.read(&mut bytes) => {
                let n = read?;
                if n == 0 { return Ok(()); }
                tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Binary(bytes[..n].to_vec().into()))).await??;
            }
            message = socket.next() => match message.context("network session closed")?? {
                Message::Binary(data) => { tokio::time::timeout(SEND_TIMEOUT, pipe.write_all(&data)).await??; }
                Message::Ping(data) => { tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(data))).await??; }
                Message::Pong(_) => {}
                Message::Close(_) => return Ok(()),
                Message::Text(_) => anyhow::bail!("binary transport required"),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn quiescence_requires_auth_and_no_live_execution_sessions() {
        let access = Access::new("fixture".into(), None);
        let mut headers = HeaderMap::new();
        assert_eq!(
            idle(State(access.clone()), headers.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        headers.insert("authorization", "Bearer fixture".parse().unwrap());
        assert_eq!(
            idle(State(access.clone()), headers.clone()).await,
            StatusCode::NO_CONTENT
        );
        let permit = access.capacity.clone().acquire_owned().await.unwrap();
        assert_eq!(
            idle(State(access.clone()), headers.clone()).await,
            StatusCode::CONFLICT
        );
        drop(permit);
        assert_eq!(idle(State(access), headers).await, StatusCode::NO_CONTENT);
    }
    #[test]
    fn network_auth_is_required_and_exact() {
        let token = "execution-only-token-with-32-characters";
        let mut headers = HeaderMap::new();
        assert!(!authorized(&headers, token));
        headers.insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(!authorized(&headers, token));
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert!(authorized(&headers, token));
        assert!(!authorized(
            &headers,
            "execution-only-token-with-32-characterX"
        ));
        assert!(router("short".into()).is_err());
        assert!(router(format!("{token}\n")).is_err());
        assert!(router(token.into()).is_ok());
    }
}
