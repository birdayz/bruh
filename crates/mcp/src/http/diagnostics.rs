//! HTTP evidence is opt-in frontend data, never a tool result or runtime summary.
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, ErrorData},
    service::ServiceError,
    transport::streamable_http_client::StreamableHttpError,
};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) type Sink = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Diagnostics {
    server: Arc<str>,
    sink: Option<Sink>,
    transport_reported: Arc<AtomicBool>,
}

impl Diagnostics {
    pub(super) fn new(server: &str, sink: Option<Sink>) -> Self {
        Self {
            server: server.into(),
            sink,
            transport_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn transport_reported(&self) -> bool {
        self.transport_reported.load(Ordering::Acquire)
    }

    pub(super) async fn transport(&self, operation: &str, detail: String) {
        self.transport_reported.store(true, Ordering::Release);
        self.report(operation, detail).await;
    }

    pub(super) async fn rpc(&self, operation: &str, error: &ErrorData) {
        self.report(
            operation,
            format!(
                "MCP JSON-RPC error {}: {}\n{}",
                error.code.0,
                error.message,
                serde_json::to_string_pretty(error).unwrap_or_default()
            ),
        )
        .await;
    }

    /// The watched HTTP transport owns typed authorization redaction. Never
    /// format its erased TransportSend error: Display can retain token bodies
    /// even after the watched send already reported a sanitized diagnostic.
    pub(crate) async fn service_error(&self, operation: &str, error: &ServiceError) {
        match error {
            ServiceError::McpError(error) => self.rpc(operation, error).await,
            ServiceError::TransportSend(_) if !self.transport_reported() => {
                self.report(operation, "MCP transport send failed".into())
                    .await;
            }
            ServiceError::TransportSend(_) => {}
            _ if !self.transport_reported() => self.report(operation, error.to_string()).await,
            _ => {}
        }
    }

    pub(crate) async fn report(&self, operation: &str, detail: String) {
        let Some(sink) = self.sink.clone() else {
            return;
        };
        let report = format!("MCP {} · {operation}\n{detail}", self.server);
        if report.len() > 32 * 1024 {
            // Disk I/O and potentially large response formatting stay outside
            // the frontend loop. The complete evidence remains owner-readable.
            let _ = tokio::task::spawn_blocking(move || {
                let report = bruh_core::tools::spill::Spill::MCP_DIAGNOSTIC.cap(
                    report,
                    32 * 1024,
                    &std::env::temp_dir(),
                );
                // The closure owns delivery too: cancelling the awaiting send
                // future must not lose evidence already captured from the SDK.
                sink(report);
            })
            .await;
        } else {
            sink(report);
        }
    }
}

pub(super) fn operation(message: &ClientJsonRpcMessage) -> String {
    match message {
        ClientJsonRpcMessage::Request(request) => match &request.request {
            ClientRequest::CallToolRequest(call) => format!("tools/call ({})", call.params.name),
            request => request.method().to_string(),
        },
        ClientJsonRpcMessage::Notification(_) => "notification send".into(),
        ClientJsonRpcMessage::Response(_) | ClientJsonRpcMessage::Error(_) => {
            "response send".into()
        }
    }
}

pub(super) fn transport_error<E: Error + Send + Sync + 'static>(
    error: &StreamableHttpError<E>,
) -> String {
    match error {
        // These SDK variants contain challenge headers or token-exchange
        // response bodies. Classify them, never format their raw contents.
        StreamableHttpError::Auth(error) => crate::oauth::diagnostic_ref(error).to_string(),
        StreamableHttpError::AuthRequired(_) => {
            "HTTP 401 Unauthorized; authorization required".into()
        }
        StreamableHttpError::InsufficientScope(_) => {
            "HTTP 403 Forbidden; insufficient scope".into()
        }
        // Headerless 401/403 responses are flattened by rmcp. Their auth
        // response bodies are no safer to log than a challenge header.
        StreamableHttpError::UnexpectedServerResponse(response)
            if response.starts_with("HTTP 401 ") || response.starts_with("HTTP 401:") =>
        {
            "HTTP 401 Unauthorized; authorization response body withheld".into()
        }
        StreamableHttpError::UnexpectedServerResponse(response)
            if response.starts_with("HTTP 403 ") || response.starts_with("HTTP 403:") =>
        {
            "HTTP 403 Forbidden; authorization response body withheld".into()
        }
        // rmcp's Client(E) does not expose E as Error::source. Explicitly walk
        // it so DNS, connection, TLS and body-read causes are not lost.
        StreamableHttpError::Client(error) => format!("Client error: {}", chain(error)),
        _ => chain(error),
    }
}

pub(super) fn chain(error: &(dyn Error + 'static)) -> String {
    let mut report = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        report.push_str("\nCaused by: ");
        report.push_str(&error.to_string());
        source = error.source();
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::{
        auth::AuthError,
        streamable_http_client::{AuthRequiredError, InsufficientScopeError},
    };
    use std::io;

    #[test]
    fn http_errors_keep_status_and_body_but_auth_errors_are_classified() {
        let error = StreamableHttpError::<io::Error>::UnexpectedServerResponse(
            "HTTP 502 Bad Gateway: {\"error\":\"upstream unavailable\"}".into(),
        );
        let report = transport_error(&error);
        assert!(report.contains("HTTP 502 Bad Gateway"));
        assert!(report.contains("upstream unavailable"));
        let auth = StreamableHttpError::<io::Error>::Auth(AuthError::TokenExchangeFailed(
            "secret-token-response".into(),
        ));
        assert!(!transport_error(&auth).contains("secret-token-response"));
        let challenge = StreamableHttpError::<io::Error>::AuthRequired(AuthRequiredError::new(
            "Bearer secret-challenge".into(),
        ));
        assert!(transport_error(&challenge).contains("HTTP 401"));
        assert!(!transport_error(&challenge).contains("secret-challenge"));
        let scope = StreamableHttpError::<io::Error>::InsufficientScope(
            InsufficientScopeError::new("Bearer secret-scope-challenge".into(), None),
        );
        assert!(transport_error(&scope).contains("HTTP 403"));
        assert!(!transport_error(&scope).contains("secret-scope-challenge"));
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let error = StreamableHttpError::<io::Error>::UnexpectedServerResponse(
                format!("HTTP {status}: secret-auth-response").into(),
            );
            assert!(transport_error(&error).contains(&format!("HTTP {status}")));
            assert!(!transport_error(&error).contains("secret-auth-response"));
        }
        assert!(
            transport_error(&StreamableHttpError::<io::Error>::SessionExpired).contains("HTTP 404")
        );
    }

    #[tokio::test]
    async fn erased_transport_errors_are_never_formatted_or_reported_twice() {
        let error =
            ServiceError::TransportSend(rmcp::transport::DynamicTransportError::from_parts(
                "fixture",
                std::any::TypeId::of::<()>(),
                Box::new(StreamableHttpError::<io::Error>::UnexpectedServerResponse(
                    "HTTP 401 Unauthorized: PRIVATE_AUTH_BODY".into(),
                )),
            ));
        assert!(error.to_string().contains("PRIVATE_AUTH_BODY"));
        for already_reported in [false, true] {
            let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
            let diagnostics = Diagnostics::new(
                "gateway",
                Some(Arc::new(move |report| {
                    let _ = reports.send(report);
                })),
            );
            if already_reported {
                diagnostics
                    .transport(
                        "subscriptions/listen",
                        "HTTP 401 Unauthorized; authorization required".into(),
                    )
                    .await;
                assert!(!received.recv().await.unwrap().contains("PRIVATE_AUTH_BODY"));
            }
            diagnostics
                .service_error("subscriptions/listen", &error)
                .await;
            if !already_reported {
                let report = received.recv().await.unwrap();
                assert!(report.contains("MCP transport send failed"));
                assert!(!report.contains("PRIVATE_AUTH_BODY"));
            }
            assert!(
                received.try_recv().is_err(),
                "duplicate transport diagnostic"
            );
        }
    }

    #[test]
    fn client_errors_keep_the_deepest_cause() {
        #[derive(Debug)]
        struct NetworkError(io::Error);
        impl std::fmt::Display for NetworkError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("TLS connection failed")
            }
        }
        impl Error for NetworkError {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&self.0)
            }
        }
        let error =
            StreamableHttpError::Client(NetworkError(io::Error::other("certificate expired")));
        assert_eq!(
            transport_error(&error),
            "Client error: TLS connection failed\nCaused by: certificate expired"
        );
    }

    #[tokio::test]
    async fn captured_report_delivery_survives_cancelling_the_waiter() {
        let (reports, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (entered, started) = tokio::sync::oneshot::channel();
        let entered = std::sync::Mutex::new(Some(entered));
        let gate = Arc::new(std::sync::Barrier::new(2));
        let blocked = gate.clone();
        let diagnostics = Diagnostics::new(
            "gateway",
            Some(Arc::new(move |report| {
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                blocked.wait();
                let _ = reports.send(report);
            })),
        );
        let waiter = tokio::spawn(async move {
            diagnostics
                .report("tools/call (query)", "body".repeat(10_000))
                .await;
        });
        started.await.unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        gate.wait();
        let report = received.recv().await.unwrap();
        let path = report
            .split("full output saved to ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .ends_with(&"body".repeat(10_000))
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn oversized_diagnostic_is_saved_in_full_not_silently_clipped() {
        let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = reports.clone();
        let diagnostics = Diagnostics::new(
            "gateway",
            Some(Arc::new(move |s| received.lock().unwrap().push(s))),
        );
        let detail = format!("HTTP 500: {}tail-sentinel", "é".repeat(20_000));
        diagnostics
            .report("tools/call (query)", detail.clone())
            .await;
        let reports = reports.lock().unwrap();
        let path = reports[0]
            .split("full output saved to ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("MCP gateway · tools/call (query)\n{detail}")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(path).unwrap();
    }
}
