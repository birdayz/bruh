//! Raw response diagnostics belong to the transport, before SSE framing loses
//! comments, unknown fields and line endings. Never read extra bytes for a dump.

use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, PROXY_AUTHORIZATION, SET_COOKIE};

pub(crate) struct ResponseDump {
    status: reqwest::StatusCode,
    head: String,
    body: Vec<u8>,
}

impl ResponseDump {
    pub(crate) fn new(response: &reqwest::Response) -> Self {
        Self::from_parts(
            Some(response.version()),
            response.status(),
            response.headers(),
        )
    }

    /// The upstream transport exposes status/headers but not HTTP version.
    pub(crate) fn from_parts(
        version: Option<reqwest::Version>,
        status: reqwest::StatusCode,
        headers: &HeaderMap,
    ) -> Self {
        Self {
            status,
            head: response_head(version, status, headers),
            body: Vec::new(),
        }
    }

    pub(crate) fn record(&mut self, bytes: &[u8]) {
        self.body.extend_from_slice(bytes);
    }

    /// The typed diagnostic gate preserves original error downcasts while
    /// exposing the full private response only through human formatting.
    pub(crate) fn attach(self, error: anyhow::Error) -> anyhow::Error {
        let body = match std::str::from_utf8(&self.body) {
            Ok(text) => display_sse(text),
            Err(_) => format!("Non-UTF-8 body (hex bytes): {:02x?}", self.body),
        };
        let summary = if self.status.is_success() {
            model_summary(&error)
        } else {
            format!("codex: HTTP {}", self.status)
        };
        let report = format!(
            "codex: HTTP response dump ({} received body bytes; sensitive headers redacted; control characters escaped)\n{}\n\n{body}",
            self.body.len(),
            self.head,
        );
        bruh_core::diagnostics::attach(error, summary, report)
    }
}

/// Application payloads and peer close metadata received by the SDK's
/// WebSocket reader. This is not RFC6455 wire framing or an invented HTTP body.
#[derive(Default)]
pub(crate) struct WebsocketDump {
    messages: Vec<Vec<u8>>,
    close: Option<PeerClose>,
}

struct PeerClose {
    code: Option<u16>,
    reason: Option<String>,
}

impl WebsocketDump {
    pub(crate) fn record(&mut self, payload: &[u8]) {
        self.messages.push(payload.to_vec());
    }

    /// A close frame without a payload supplies neither a code nor a reason;
    /// an explicitly empty reason is retained as an empty string instead.
    pub(crate) fn record_close(&mut self, code: Option<u16>, reason: Option<&str>) {
        self.close = Some(PeerClose {
            code,
            reason: reason.map(str::to_owned),
        });
    }

    pub(crate) fn attach(self, error: anyhow::Error) -> anyhow::Error {
        let bytes: usize = self.messages.iter().map(Vec::len).sum();
        let body = self
            .messages
            .iter()
            .map(|message| match std::str::from_utf8(message) {
                Ok(text) => display_text(&redact_turn_state(text)),
                Err(_) => format!("Non-UTF-8 message (hex bytes): {message:02x?}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut summary = model_summary(&error);
        if let Some(code) = self.close.as_ref().and_then(|close| close.code) {
            summary.push_str(&format!(" (WebSocket close code {code})"));
        }
        let close = self.close.map_or_else(String::new, |close| {
            let code = close
                .code
                .map_or_else(|| "not supplied".into(), |code| code.to_string());
            // Debug quotes and escapes all controls, including line breaks,
            // so an untrusted reason cannot inject another diagnostic line.
            let reason = close
                .reason
                .map_or_else(|| "not supplied".into(), |reason| format!("{reason:?}"));
            format!("\nPeer WebSocket close: code {code}; reason {reason}")
        });
        let report = format!(
            "codex: WebSocket response dump ({} received messages; {bytes} payload bytes; control characters escaped){close}\n\n{body}",
            self.messages.len(),
        );
        bruh_core::diagnostics::attach(error, summary, report)
    }
}

fn display_sse(text: &str) -> String {
    let mut result = String::new();
    for line in text.split_inclusive('\n') {
        if let Some(data) = line.strip_prefix("data:")
            && let std::borrow::Cow::Owned(scrubbed) = redact_turn_state(data)
        {
            result.push_str("data: ");
            result.push_str(&scrubbed);
            if line.ends_with('\n') {
                result.push('\n');
            }
        } else {
            result.push_str(line);
        }
    }
    display_text(&redact_turn_state(&result))
}

fn redact_turn_state(text: &str) -> std::borrow::Cow<'_, str> {
    fn redact(value: &mut serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(fields) => {
                let mut changed = false;
                for (name, value) in fields {
                    if name.eq_ignore_ascii_case(crate::turn_state::HEADER) {
                        *value = "<redacted>".into();
                        changed = true;
                    } else {
                        changed |= redact(value);
                    }
                }
                changed
            }
            serde_json::Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| changed | redact(item)),
            _ => false,
        }
    }
    if let Ok(mut value) = serde_json::from_str(text)
        && redact(&mut value)
    {
        return value.to_string().into();
    }
    text.into()
}

/// Model summaries use typed classifications or fixed protocol labels, never
/// arbitrary error text: SDK HTTP errors and native parse failures can echo
/// complete response bodies or instructions in their cause chains.
pub(crate) fn model_summary(error: &anyhow::Error) -> String {
    use codex_api::ApiError;
    use codex_client::TransportError;

    if let Some(error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ApiError>())
    {
        return match error {
            ApiError::Api { status, .. } => format!("codex: HTTP {status}"),
            ApiError::Transport(error) => match error {
                TransportError::Http { status, .. } => format!("codex: HTTP {status}"),
                TransportError::Policy(_) => "codex: network policy denied the request".into(),
                TransportError::RetryLimit => "codex: retry limit reached".into(),
                TransportError::Timeout => "codex: request timed out".into(),
                TransportError::Connection(_) => "codex: connection failed".into(),
                TransportError::Network(_) => "codex: network error".into(),
                TransportError::Build(_) => "codex: request could not be built".into(),
                TransportError::ResponseTooLarge { max_bytes } => {
                    format!("codex: response exceeds the {max_bytes} byte limit")
                }
            },
            ApiError::Stream(message) => match message.as_str() {
                "websocket closed by server before response.completed"
                | "stream closed before response.completed"
                | "idle timeout waiting for websocket"
                | "idle timeout sending websocket request"
                | "idle timeout waiting for SSE"
                | "websocket connection is closed"
                | "response event consumer dropped"
                | "unexpected binary websocket event"
                | "websocket closed" => format!("codex: {message}"),
                _ => "codex: response stream failed".into(),
            },
            ApiError::ResponseIncomplete(reason) => match reason.as_str() {
                "max_output_tokens" | "content_filter" | "interrupted" => {
                    format!("codex: incomplete response ({reason})")
                }
                _ => "codex: incomplete response".into(),
            },
            ApiError::ContentFilter => "codex: response blocked by content filter".into(),
            ApiError::ContextWindowExceeded => "codex: context window exceeded".into(),
            ApiError::QuotaExceeded => "codex: quota exceeded".into(),
            ApiError::UsageNotIncluded => "codex: response usage not included".into(),
            ApiError::Retryable { .. } => "codex: retryable upstream failure".into(),
            ApiError::RateLimitExceeded { .. } | ApiError::RateLimit(_) => {
                "codex: rate limit exceeded".into()
            }
            ApiError::InvalidRequest { .. } => "codex: invalid request".into(),
            ApiError::InvalidPrompt { .. } => "codex: invalid prompt".into(),
            ApiError::CyberPolicy { .. } => "codex: request blocked by cyber policy".into(),
            ApiError::BioPolicy { .. } => "codex: request blocked by bio policy".into(),
            ApiError::MisalignmentPolicyViolation { .. } => {
                "codex: request blocked by misalignment policy".into()
            }
            ApiError::FlexUnavailable => "codex: Flex capacity unavailable".into(),
            ApiError::ServerOverloaded { .. } => "codex: server overloaded".into(),
        };
    }
    if error.downcast_ref::<crate::auth::Refused>().is_some() {
        return "codex: token refused; run `bruh providers codex/<name> login` to renew".into();
    }
    if let Some(failure) = error.downcast_ref::<bruh_core::provider::ResponseFailure>() {
        return if failure.is_truncated() {
            "codex: response cut off at the output limit (max_output_tokens)"
        } else {
            "codex: terminal response could not be used"
        }
        .into();
    }
    if error.downcast_ref::<crate::Interrupted>().is_some() {
        return "codex: stream interrupted".into();
    }
    if error.chain().any(|cause| cause.is::<std::str::Utf8Error>()) {
        return "codex: response contains invalid UTF-8".into();
    }
    if error.chain().any(|cause| cause.is::<serde_json::Error>()) {
        return "codex: malformed response event".into();
    }
    "codex: response request failed".into()
}

// Keep line breaks readable, but escape terminal controls in the added dump
// for the plain stdout frontend. This is a readable escaped view, not raw bytes.
fn display_text(text: &str) -> String {
    let mut displayed = String::new();
    for character in text.chars() {
        if character.is_control() && !matches!(character, '\n' | '\t') {
            displayed.extend(character.escape_default());
        } else {
            displayed.push(character);
        }
    }
    displayed
}

fn response_head(
    version: Option<reqwest::Version>,
    status: reqwest::StatusCode,
    headers: &HeaderMap,
) -> String {
    let version = version.map_or_else(|| "HTTP (version unavailable)".into(), |v| format!("{v:?}"));
    let mut head = format!("{version} {status}");
    for (name, value) in headers {
        let value = if value.is_sensitive()
            || [AUTHORIZATION, PROXY_AUTHORIZATION, COOKIE, SET_COOKIE].contains(name)
            || name == "x-api-key"
            || name == crate::turn_state::HEADER
        {
            "<redacted>".to_owned()
        } else {
            // HeaderValue's Debug representation escapes non-text bytes rather
            // than silently replacing them. Ordinary header text stays plain.
            value
                .to_str()
                .map(display_text)
                .unwrap_or_else(|_| format!("{value:?}"))
        };
        head.push_str(&format!("\n{name}: {value}"));
    }
    head
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn response_headers_keep_metadata_and_redact_secrets() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("request-123"));
        headers.append(SET_COOKIE, HeaderValue::from_static("session=secret-one"));
        headers.append(SET_COOKIE, HeaderValue::from_static("other=secret-two"));
        headers.insert(COOKIE, HeaderValue::from_static("session=secret-three"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-four"),
        );
        headers.insert(
            PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic secret-five"),
        );
        let mut sensitive = HeaderValue::from_static("secret-six");
        sensitive.set_sensitive(true);
        headers.insert("x-sensitive", sensitive);
        headers.insert("x-api-key", HeaderValue::from_static("secret-seven"));
        headers.insert(
            crate::turn_state::HEADER,
            HeaderValue::from_static("secret-eight"),
        );
        let head = response_head(
            Some(reqwest::Version::HTTP_2),
            reqwest::StatusCode::OK,
            &headers,
        );
        assert!(head.starts_with("HTTP/2.0 200 OK"), "{head}");
        assert!(head.contains("x-request-id: request-123"), "{head}");
        assert_eq!(head.matches("<redacted>").count(), 8, "{head}");
        assert!(!head.contains("secret"), "{head}");
    }

    #[test]
    fn diagnostics_do_not_expose_turn_state_metadata() {
        let payload = r#"{"response":{"headers":{"X-Codex-Turn-State":"opaque-secret","x-request-id":"req-1"}}}"#;
        let ws = redact_turn_state(payload);
        let sse = display_sse(&format!("data: {payload}\n"));
        for scrubbed in [ws.as_ref(), &sse] {
            assert!(!scrubbed.contains("opaque-secret"));
            assert!(scrubbed.contains("<redacted>"));
            assert!(scrubbed.contains("req-1"));
        }
    }

    #[test]
    fn terminal_controls_are_escaped_without_truncating_text() {
        assert_eq!(
            display_text("data: héllo\r\n: \u{1b}]52;c;secret\u{7}\n\t\0"),
            "data: héllo\\r\n: \\u{1b}]52;c;secret\\u{7}\n\t\\u{0}"
        );
    }

    #[test]
    fn websocket_dumps_keep_message_boundaries_and_typed_errors_without_fake_http_metadata() {
        let mut dump = WebsocketDump::default();
        dump.record(b"first\x1b\nmessage");
        dump.record(&[0xff, 0x01]);
        dump.record_close(Some(1011), Some("échec\u{1b}[31m\r\n\t"));
        let error = dump.attach(
            crate::Interrupted::new("codex: stream interrupted", anyhow::anyhow!("closed"), true)
                .into(),
        );
        let displayed = bruh_core::diagnostics::diagnostic_error(&error);
        assert!(
            displayed.contains("WebSocket response dump (2 received messages; 16 payload bytes"),
            "{displayed}"
        );
        assert!(displayed.contains("first\\u{1b}\nmessage"), "{displayed}");
        assert!(
            displayed.contains("Non-UTF-8 message (hex bytes): [ff, 01]"),
            "{displayed}"
        );
        assert!(
            displayed
                .contains("Peer WebSocket close: code 1011; reason \"échec\\u{1b}[31m\\r\\n\\t\""),
            "{displayed}"
        );
        assert!(!displayed.contains('\u{1b}'), "{displayed}");
        assert!(!displayed.contains("HTTP"), "{displayed}");
        let model = bruh_core::diagnostics::model_error(&error);
        assert!(model.contains("WebSocket close code 1011"), "{model}");
        for private in ["first", "échec", "received messages", "hex bytes"] {
            assert!(!model.contains(private), "{model}");
            assert!(!error.to_string().contains(private));
        }
        assert!(
            error
                .downcast_ref::<crate::Interrupted>()
                .unwrap()
                .retryable
        );
    }

    #[test]
    fn websocket_close_without_payload_differs_from_an_empty_reason_and_preserves_refusals() {
        let error = WebsocketDump::default().attach(anyhow::anyhow!("stream ended"));
        assert!(!bruh_core::diagnostics::diagnostic_error(&error).contains("Peer WebSocket close"));
        for (code, reason, expected) in [
            (None, None, "code not supplied; reason not supplied"),
            (Some(1000), Some(""), "code 1000; reason \"\""),
        ] {
            let mut dump = WebsocketDump::default();
            dump.record_close(code, reason);
            let error =
                dump.attach(crate::auth::Refused::new("token refused".into(), "test-token").into());
            let displayed = bruh_core::diagnostics::diagnostic_error(&error);
            assert!(
                displayed.contains(&format!("Peer WebSocket close: {expected}")),
                "{displayed}"
            );
            assert!(
                displayed.contains("WebSocket response dump (0 received messages; 0 payload bytes"),
                "{displayed}"
            );
            assert!(!displayed.contains("HTTP"), "{displayed}");
            assert!(error.downcast_ref::<crate::auth::Refused>().is_some());
            let model = bruh_core::diagnostics::model_error(&error);
            assert!(model.contains("providers codex/<name> login"), "{model}");
            assert!(!model.contains("received messages"), "{model}");
            assert!(!model.contains("Peer WebSocket close"), "{model}");
        }
    }

    #[test]
    fn http_model_summary_excludes_sdk_body_headers_and_untrusted_outer_context() {
        let status = reqwest::StatusCode::INSUFFICIENT_STORAGE;
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-request-id",
            HeaderValue::from_static("PRIVATE_HEADER_SENTINEL"),
        );
        let body = format!(
            "FULL_HTTP_BODY_SENTINEL\n{}\u{1b}",
            "echoed instructions héllo ".repeat(4096)
        );
        let mut dump = ResponseDump::from_parts(None, status, &headers);
        dump.record(&body.as_bytes()[..17]);
        dump.record(&body.as_bytes()[17..]);
        let error = dump.attach(
            codex_api::ApiError::Transport(codex_client::TransportError::Http {
                status,
                url: None,
                headers: Some(headers),
                body: Some(body.clone()),
                retry_after: None,
            })
            .into(),
        );
        assert_eq!(error.to_string(), format!("codex: HTTP {status}"));
        let error = error.context("UNTRUSTED_OUTER_CONTEXT_SENTINEL");
        let model = bruh_core::diagnostics::model_error(&error);
        assert_eq!(model, format!("codex: HTTP {status}"));
        for private in [
            "FULL_HTTP_BODY_SENTINEL",
            "PRIVATE_HEADER_SENTINEL",
            "UNTRUSTED_OUTER_CONTEXT_SENTINEL",
        ] {
            assert!(!model.contains(private), "{model}");
        }
        let human = bruh_core::diagnostics::diagnostic_error(&error);
        assert_eq!(human.matches("HTTP response dump").count(), 1);
        assert_eq!(human.matches(&model).count(), 1);
        assert!(!human.ends_with("Provider error"));
        assert_eq!(human.matches(&display_text(&body)).count(), 1);
        assert!(human.contains("PRIVATE_HEADER_SENTINEL"));
        assert!(human.contains("UNTRUSTED_OUTER_CONTEXT_SENTINEL"));
        assert!(human.contains(&format!("{} received body bytes", body.len())));
        assert!(matches!(
            error.downcast_ref::<codex_api::ApiError>(),
            Some(codex_api::ApiError::Transport(codex_client::TransportError::Http {
                body: Some(original), ..
            })) if original == &body
        ));
    }

    #[test]
    fn websocket_model_summary_keeps_close_class_and_code_but_not_payload_or_reason() {
        let payload = format!(
            "{{\"type\":\"unknown\",\"payload\":\"WS_BODY_SENTINEL {}\"}}",
            "opaque héllo ".repeat(4096)
        );
        let mut dump = WebsocketDump::default();
        dump.record(payload.as_bytes());
        dump.record(&[0xff, 0x01]);
        dump.record_close(Some(1011), Some("PRIVATE_CLOSE_REASON_SENTINEL\u{1b}\n"));
        let error = dump.attach(
            codex_api::ApiError::Stream(
                "websocket closed by server before response.completed".into(),
            )
            .into(),
        );
        let model = bruh_core::diagnostics::model_error(&error);
        assert!(
            model.contains("websocket closed by server before response.completed"),
            "{model}"
        );
        assert!(model.contains("WebSocket close code 1011"), "{model}");
        for private in [
            "WS_BODY_SENTINEL",
            "PRIVATE_CLOSE_REASON_SENTINEL",
            "received messages",
            "hex bytes",
        ] {
            assert!(!model.contains(private), "{model}");
            assert!(!error.to_string().contains(private));
        }
        let human = bruh_core::diagnostics::diagnostic_error(&error);
        assert_eq!(human.matches("WebSocket response dump").count(), 1);
        assert_eq!(human.matches(&model).count(), 1);
        assert!(!human.ends_with("Provider error"));
        assert_eq!(human.matches(&payload).count(), 1);
        assert!(human.contains(&format!(
            "2 received messages; {} payload bytes",
            payload.len() + 2
        )));
        assert!(human.contains("Non-UTF-8 message (hex bytes): [ff, 01]"));
        assert!(human.contains("reason \"PRIVATE_CLOSE_REASON_SENTINEL\\u{1b}\\n\""));
        assert!(!human.contains('\u{1b}'));
        assert!(error.downcast_ref::<codex_api::ApiError>().is_some());
    }

    #[test]
    fn arbitrary_provider_error_messages_are_not_used_as_model_summaries() {
        let private = "ARBITRARY_PROVIDER_PAYLOAD_SENTINEL".repeat(4096);
        for cause in [
            anyhow::Error::new(codex_api::ApiError::Api {
                status: reqwest::StatusCode::BAD_REQUEST,
                message: private.clone(),
            }),
            codex_api::ApiError::Stream(private.clone()).into(),
            codex_api::ApiError::ResponseIncomplete(private.clone()).into(),
            codex_api::ApiError::Retryable {
                message: private.clone(),
                retry_after: None,
            }
            .into(),
            codex_api::ApiError::InvalidRequest {
                message: private.clone(),
            }
            .into(),
            codex_api::ApiError::Transport(codex_client::TransportError::Network(private.clone()))
                .into(),
            anyhow::anyhow!(private.clone()),
        ] {
            let error = WebsocketDump::default().attach(cause);
            let model = bruh_core::diagnostics::model_error(&error);
            assert!(model.starts_with("codex:"), "{model}");
            assert!(model.len() < 100, "{model}");
            assert!(
                !model.contains("ARBITRARY_PROVIDER_PAYLOAD_SENTINEL"),
                "{model}"
            );
            assert!(
                !error
                    .to_string()
                    .contains("ARBITRARY_PROVIDER_PAYLOAD_SENTINEL")
            );
            let human = bruh_core::diagnostics::diagnostic_error(&error);
            assert!(human.contains(&private));
            assert_eq!(human.matches("WebSocket response dump").count(), 1);
        }
    }

    #[test]
    fn measured_native_failure_remains_typed_without_echoing_its_message() {
        let usage = bruh_core::Usage {
            input: 12,
            output: 4,
            ..Default::default()
        };
        let ttft = Some(std::time::Duration::from_millis(20));
        let mut dump = ResponseDump::from_parts(None, reqwest::StatusCode::OK, &HeaderMap::new());
        dump.record(b"NATIVE_CAPTURE_SENTINEL");
        let error = dump.attach(
            bruh_core::provider::ResponseFailure::new("NATIVE_CAUSE_SENTINEL", usage, ttft).into(),
        );
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .unwrap();
        assert_eq!(failure.usage(), usage);
        assert_eq!(failure.ttft(), ttft);
        let model = bruh_core::diagnostics::model_error(&error);
        assert_eq!(model, "codex: terminal response could not be used");
        assert!(!model.contains("NATIVE_"));
        let human = bruh_core::diagnostics::diagnostic_error(&error);
        assert!(human.contains("NATIVE_CAPTURE_SENTINEL"));
        assert!(human.contains("NATIVE_CAUSE_SENTINEL"));
        assert_eq!(human.matches("HTTP response dump").count(), 1);

        let truncated = ResponseDump::from_parts(None, reqwest::StatusCode::OK, &HeaderMap::new())
            .attach(
                bruh_core::provider::ResponseFailure::truncated(
                    "NATIVE_CAUSE_SENTINEL",
                    usage,
                    ttft,
                )
                .into(),
            );
        assert_eq!(
            bruh_core::diagnostics::model_error(&truncated),
            "codex: response cut off at the output limit (max_output_tokens)"
        );
    }

    #[test]
    fn non_utf8_bodies_are_lossless_hex_not_replacement_characters() {
        let dump = ResponseDump {
            status: reqwest::StatusCode::OK,
            head: "HTTP/1.1 200 OK".into(),
            body: vec![b'a', 0xff, 0xc3],
        };
        let error = dump.attach(anyhow::anyhow!("invalid UTF-8"));
        let diagnostic = bruh_core::diagnostics::diagnostic_error(&error);
        assert!(diagnostic.contains("hex bytes): [61, ff, c3]"));
        assert!(diagnostic.contains("invalid UTF-8"));
        let model = bruh_core::diagnostics::model_error(&error);
        assert!(!model.contains("hex bytes"), "{model}");
        assert!(!error.to_string().contains("hex bytes"));
    }
}
