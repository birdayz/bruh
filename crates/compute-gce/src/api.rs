//! The GCE REST v1 control plane. Everything goes through [`Api`], so tests
//! drive the provider against an in-memory fake.
use crate::{Gce, auth::Auth};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::OnceLock, time::Duration};
use tokio::time::Instant;

const BASE: &str = "https://compute.googleapis.com/compute/v1/";
/// `zoneOperations.wait` blocks for up to two minutes on the server side.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
    Delete,
}

#[async_trait::async_trait]
pub(crate) trait Api: Send + Sync {
    /// `path` is relative to the compute v1 root, e.g. `projects/p/zones/z/instances`.
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<(u16, Value)>;
    /// The controller's current access token, for gcloud subprocesses (IAP).
    async fn token(&self) -> Result<String>;
}

pub(crate) struct Http {
    pub(crate) auth: Auth,
    base: String,
    client: OnceLock<reqwest::Client>,
}

impl Http {
    pub(crate) fn new(auth: Auth) -> Self {
        Self {
            auth,
            base: BASE.into(),
            client: OnceLock::new(),
        }
    }
    #[cfg(test)]
    pub(crate) fn with_base(auth: Auth, base: String) -> Self {
        Self {
            auth,
            base,
            client: OnceLock::new(),
        }
    }
    fn client(&self) -> Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(30))
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build the GCE HTTP client")?;
        Ok(self.client.get_or_init(|| client))
    }
    async fn send_once(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        token: &str,
    ) -> Result<(u16, Value)> {
        let client = self.client()?;
        let url = format!("{}{path}", self.base);
        let mut request = match method {
            Method::Get => client.get(&url),
            Method::Post => client.post(&url),
            Method::Delete => client.delete(&url),
        }
        .bearer_auth(token)
        .query(query);
        if let Some(body) = body {
            request = request.json(body);
        } else if method == Method::Post {
            request = request.header("content-length", "0");
        }
        let response = request
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("GCE {method:?} {path}: {}", e.without_url()))?;
        let status = response.status().as_u16();
        let text = response.text().await.context("read GCE response")?;
        let value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        Ok((status, value))
    }
}

#[async_trait::async_trait]
impl Api for Http {
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let token = self.auth.token().await?;
        let (status, value) = self
            .send_once(method, path, query, body.as_ref(), &token)
            .await?;
        if status == 401 {
            self.auth.invalidate_if(&token).await;
            let fresh = self.auth.token().await?;
            if fresh != token {
                return self
                    .send_once(method, path, query, body.as_ref(), &fresh)
                    .await;
            }
        }
        Ok((status, value))
    }
    async fn token(&self) -> Result<String> {
        self.auth.token().await
    }
}

#[derive(Debug)]
pub(crate) struct GceError {
    pub(crate) status: u16,
    pub(crate) reason: String,
    pub(crate) message: String,
}
impl std::fmt::Display for GceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GCE {} {}: {}", self.status, self.reason, self.message)
    }
}
impl std::error::Error for GceError {}

pub(crate) fn status_of(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<GceError>().map(|e| e.status)
}

fn api_error(status: u16, body: &Value) -> GceError {
    let error = &body["error"];
    GceError {
        status,
        reason: error["errors"][0]["reason"]
            .as_str()
            .or(error["status"].as_str())
            .unwrap_or("error")
            .into(),
        message: error["message"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| {
                body.as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(500)
                    .collect()
            }),
    }
}

/// The error of a `DONE` operation, if any.
pub(crate) fn operation_error(op: &Value) -> Option<String> {
    let errors = op["error"]["errors"].as_array()?;
    let text: Vec<String> = errors
        .iter()
        .map(|e| {
            format!(
                "{}: {}",
                e["code"].as_str().unwrap_or("ERROR"),
                e["message"].as_str().unwrap_or_default()
            )
        })
        .collect();
    (!text.is_empty()).then(|| text.join("; "))
}

pub(crate) fn last_segment(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

impl Gce {
    pub(crate) fn zone_path(&self, rest: &str) -> String {
        format!(
            "projects/{}/zones/{}/{rest}",
            self.config.project, self.config.zone
        )
    }
    pub(crate) fn global_path(&self, rest: &str) -> String {
        format!("projects/{}/global/{rest}", self.config.project)
    }
    pub(crate) fn deadline(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.config.timeout_secs)
    }
    /// A GCE `requestId`: a UUID derived from the provider and the parts, so a
    /// retry of a lost reply is deduplicated server-side.
    pub(crate) fn request_uuid(&self, parts: &[&str]) -> String {
        let mut hash = Sha256::new();
        hash.update(self.name.as_bytes());
        for part in parts {
            hash.update([0]);
            hash.update(part.as_bytes());
        }
        let bytes: [u8; 16] = hash.finalize()[..16].try_into().expect("16 bytes");
        uuid::Builder::from_random_bytes(bytes)
            .into_uuid()
            .to_string()
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        let (status, value) = self.api.request(method, path, query, body).await?;
        if !(200..300).contains(&status) {
            return Err(api_error(status, &value).into());
        }
        Ok(value)
    }
    /// `None` when the resource does not exist.
    pub(crate) async fn get(&self, path: &str) -> Result<Option<Value>> {
        match self.call(Method::Get, path, &[], None).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if status_of(&error) == Some(404) => Ok(None),
            Err(error) => Err(error),
        }
    }
    pub(crate) async fn list_all(&self, path: &str, filter: &str) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut query = vec![("filter", filter.to_string())];
            if let Some(token) = page.take() {
                query.push(("pageToken", token));
            }
            let value = self.call(Method::Get, path, &query, None).await?;
            if let Some(list) = value["items"].as_array() {
                items.extend(list.iter().cloned());
            }
            match value["nextPageToken"].as_str() {
                Some(token) if !token.is_empty() => page = Some(token.into()),
                _ => return Ok(items),
            }
        }
    }
    /// Submits a long-running mutation, returning its (possibly unfinished) Operation.
    pub(crate) async fn submit(
        &self,
        method: Method,
        path: &str,
        request_id: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        self.call(method, path, &[("requestId", request_id.to_string())], body)
            .await
    }
    /// Polls an Operation until `DONE`; an operation error is an error.
    pub(crate) async fn wait(&self, op: Value, deadline: Instant) -> Result<Value> {
        let op = self.settle(op, deadline).await?;
        let name = op["name"].as_str().unwrap_or("?");
        if op["status"] != "DONE" {
            bail!(
                "timed out waiting for GCE operation {name} ({}); it may still complete",
                op["status"].as_str().unwrap_or("?")
            );
        }
        if let Some(error) = operation_error(&op) {
            bail!(
                "GCE operation {name} ({}) failed: {error}",
                op["operationType"].as_str().unwrap_or("?")
            );
        }
        Ok(op)
    }
    /// Polls an Operation until `DONE` or the deadline, returning its last state.
    pub(crate) async fn settle(&self, mut op: Value, deadline: Instant) -> Result<Value> {
        loop {
            if op["status"] == "DONE" || Instant::now() >= deadline {
                return Ok(op);
            }
            let name = op["name"]
                .as_str()
                .context("GCE operation without a name")?;
            let path = match (op["zone"].as_str(), op["region"].as_str()) {
                (Some(zone), _) => format!(
                    "projects/{}/zones/{}/operations/{name}/wait",
                    self.config.project,
                    last_segment(zone)
                ),
                (None, Some(region)) => format!(
                    "projects/{}/regions/{}/operations/{name}/wait",
                    self.config.project,
                    last_segment(region)
                ),
                (None, None) => self.global_path(&format!("operations/{name}/wait")),
            };
            let next = self.call(Method::Post, &path, &[], None).await?;
            if next["status"] != "DONE" {
                tokio::time::sleep(self.poll).await;
            }
            op = next;
        }
    }
    pub(crate) async fn operate(
        &self,
        method: Method,
        path: &str,
        request_id: &str,
        body: Option<Value>,
        deadline: Instant,
    ) -> Result<Value> {
        let op = self.submit(method, path, request_id, body).await?;
        self.wait(op, deadline).await
    }
    /// An insert under a deterministic `requestId`. GCE replays the original
    /// operation for a known ID for a while, so a replayed failure, or a
    /// replayed success whose resource has since been deleted, is retried
    /// once under a fresh ID.
    pub(crate) async fn insert(
        &self,
        path: &str,
        request_id: &str,
        body: Value,
        deadline: Instant,
    ) -> Result<Value> {
        let fresh = |body: Value| async move {
            let op = self
                .submit(
                    Method::Post,
                    path,
                    &uuid::Uuid::new_v4().to_string(),
                    Some(body),
                )
                .await?;
            self.wait(op, deadline).await
        };
        let op = self
            .submit(Method::Post, path, request_id, Some(body.clone()))
            .await?;
        if op["status"] == "DONE" && operation_error(&op).is_some() {
            return fresh(body).await;
        }
        let op = self.wait(op, deadline).await?;
        let name = body["name"]
            .as_str()
            .context("insert without a resource name")?;
        if self.get(&format!("{path}/{name}")).await?.is_none() {
            return fresh(body).await;
        }
        Ok(op)
    }
    /// Deletes a resource; a missing one is already deleted.
    pub(crate) async fn delete_resource(
        &self,
        path: &str,
        request_id: &str,
        deadline: Instant,
    ) -> Result<()> {
        match self
            .operate(Method::Delete, path, request_id, None, deadline)
            .await
        {
            Err(error) if status_of(&error) == Some(404) => Ok(()),
            other => other.map(drop),
        }
    }
}

pub(crate) fn filter(terms: &[(&str, &str)]) -> String {
    terms
        .iter()
        .map(|(field, value)| format!("({field} = \"{value}\")"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct SequenceTokens {
        tokens: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::auth::TokenHttp for SequenceTokens {
        async fn post_form(&self, _: &str, _: String) -> Result<(u16, String)> {
            unreachable!()
        }
        async fn metadata(&self, _: &str) -> Result<(u16, String)> {
            let token = self.tokens.lock().unwrap().remove(0);
            Ok((
                200,
                format!(r#"{{"access_token":"{token}","expires_in":3599}}"#),
            ))
        }
    }

    #[tokio::test]
    async fn http_invalidates_cached_token_and_retries_once_on_401() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let server = tokio::spawn({
            let seen_auth = seen_auth.clone();
            async move {
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut buf = vec![0; 4096];
                    let n = stream.read(&mut buf).await.unwrap();
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let auth_line = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                        .unwrap()
                        .to_string();
                    let is_fresh = auth_line.contains("Bearer ya29.fresh");
                    seen_auth.lock().unwrap().push(auth_line);
                    let response = if is_fresh {
                        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    };
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            }
        });
        let mut auth = Auth::new(crate::Credentials::Metadata);
        auth.http = Arc::new(SequenceTokens {
            tokens: Mutex::new(vec!["ya29.stale".into(), "ya29.fresh".into()]),
        });
        // Prime the cache with the stale token first.
        assert_eq!(auth.token().await.unwrap(), "ya29.stale");
        let http = Http::with_base(auth, format!("http://{addr}/"));
        let (status, body) = http
            .request(Method::Get, "projects/p/zones/z/instances", &[], None)
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);
        server.await.unwrap();
        assert_eq!(seen_auth.lock().unwrap().len(), 2);
    }
}
