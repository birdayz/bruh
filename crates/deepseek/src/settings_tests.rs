use super::*;
use serde_json::json;

#[test]
fn omitted_settings_preserve_ambient_defaults() {
    let settings: Settings = serde_json::from_str("{}").unwrap();
    assert!(settings.base_url.is_none());
    assert!(settings.api_key.is_none());
    assert!(settings.model.is_none());

    let ambient = DeepSeek::new();
    for provider in [
        DeepSeek::from_settings(settings).unwrap(),
        DeepSeek::from_settings(Settings::default()).unwrap(),
        DeepSeek::default(),
    ] {
        assert_eq!(provider.base_url, ambient.base_url);
        assert_eq!(provider.api_key, ambient.api_key);
        assert_eq!(provider.default_model(), ambient.default_model());
    }

    let provider = DeepSeek::from_settings(Settings {
        model: Some("instance-model".into()),
        ..Settings::default()
    })
    .unwrap();
    assert_eq!(provider.base_url, ambient.base_url);
    assert_eq!(provider.api_key, ambient.api_key);
    assert_eq!(provider.default_model(), "instance-model");
}

#[test]
fn settings_reject_unknown_fields_and_non_string_values() {
    for value in [
        json!({ "api_kee": "synthetic-key" }),
        json!({ "base_url": 42 }),
        json!({ "api_key": false }),
        json!({ "model": ["deepseek-v4-pro"] }),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

#[test]
fn settings_reject_blank_explicit_values() {
    for field in ["base_url", "api_key", "model"] {
        for blank in ["", " ", "\n\t", "\u{2003}"] {
            let settings = serde_json::from_value(json!({ (field): blank })).unwrap();
            let error = DeepSeek::from_settings(settings)
                .err()
                .expect("blank settings must fail");
            assert!(error.to_string().contains(field));
        }
    }
}

#[test]
fn settings_reject_invalid_or_non_http_base_urls() {
    for base_url in [
        "not a URL",
        "/coding/v1",
        "ftp://example.test/v1",
        "file:///coding/v1",
        "data:text/plain,hello",
        "https://",
        "http://[::1",
        "https://example.test:invalid/v1",
        "https://exa mple.test/v1",
    ] {
        let error = DeepSeek::from_settings(Settings {
            base_url: Some(base_url.into()),
            ..Settings::default()
        })
        .err()
        .expect("invalid base URL must fail");
        assert!(error.to_string().contains("base_url"));
    }
}

#[test]
fn explicit_settings_keep_instances_independent_without_network() {
    let first = DeepSeek::from_settings(Settings {
        base_url: Some("http://127.0.0.1:8101/coding/v1///".into()),
        api_key: Some("first-synthetic-key".into()),
        model: Some("first-model".into()),
        ..Settings::default()
    })
    .unwrap();
    let second = DeepSeek::from_settings(
        serde_json::from_value(json!({
            "base_url": "https://second.example.test/coding/v1/",
            "api_key": "second-synthetic-key",
            "model": "second-model"
        }))
        .unwrap(),
    )
    .unwrap();

    for (provider, base_url, api_key, model) in [
        (
            &first,
            "http://127.0.0.1:8101/coding/v1",
            "first-synthetic-key",
            "first-model",
        ),
        (
            &second,
            "https://second.example.test/coding/v1",
            "second-synthetic-key",
            "second-model",
        ),
    ] {
        assert_eq!(provider.base_url, base_url);
        assert_eq!(provider.api_key.as_deref(), Some(api_key));
        assert_eq!(provider.default_model(), model);
        assert!(provider.ready().is_ok());
        let request = provider
            .authorized(provider.http.get(format!("{base_url}/models")))
            .build()
            .unwrap();
        assert_eq!(request.url().as_str(), format!("{base_url}/models"));
        assert_eq!(
            request.headers()["authorization"],
            format!("Bearer {api_key}")
        );
    }

    *first.models.try_lock().unwrap() = Some(Vec::new());
    assert!(second.models.try_lock().unwrap().is_none());
}

fn headers(pairs: &[(&str, &str)]) -> Settings {
    Settings {
        extra_headers: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Settings::default()
    }
}

async fn sent_headers(
    provider: DeepSeek,
    conversation_id: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let (origin, seen) = bruh_core::headers::capture_request_headers();
    let mut provider = provider.with_base_url(format!("{origin}/v1"));
    provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    let _ = provider
        .stream(
            Request {
                conversation_id,
                model: "m",
                effort: None,
                system: "s",
                items: &[bruh_core::Item::user("hi")],
                tools: &[],
                output: Default::default(),
            },
            &tx,
        )
        .await;
    seen.try_iter().last().unwrap()
}

#[tokio::test]
async fn extra_headers_carry_the_conversation_id_and_are_omitted_without_one() {
    let build = || {
        DeepSeek::from_settings(headers(&[
            ("X-Claude-Code-Session-Id", "{conversation_id}"),
            ("X-Team", "core"),
        ]))
        .unwrap()
    };
    let sent = sent_headers(build(), Some("session-1")).await;
    assert_eq!(sent["x-claude-code-session-id"], "session-1");
    assert_eq!(sent["x-team"], "core");
    let sent = sent_headers(build(), None).await;
    assert!(!sent.contains_key("x-claude-code-session-id"));
    assert_eq!(sent["x-team"], "core");
}

#[test]
fn extra_headers_reject_unknown_variables_and_reserved_names() {
    for pairs in [
        &[("X-A", "{session}")][..],
        &[("Authorization", "Bearer x")][..],
        &[("User-Agent", "x")][..],
        &[("bad name", "v")][..],
    ] {
        let error = DeepSeek::from_settings(headers(pairs))
            .err()
            .expect("must fail");
        assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
    }
}

#[test]
fn max_output_tokens_is_a_positive_integer() {
    let provider = DeepSeek::from_settings(
        serde_json::from_value(json!({ "max_output_tokens": 393216 })).unwrap(),
    )
    .unwrap();
    assert_eq!(provider.max_output, Some(393_216));
    assert!(
        DeepSeek::from_settings(Settings::default())
            .unwrap()
            .max_output
            .is_none()
    );
    let error =
        DeepSeek::from_settings(serde_json::from_value(json!({ "max_output_tokens": 0 })).unwrap())
            .err()
            .expect("zero must fail");
    assert!(error.to_string().contains("max_output_tokens"));
    for value in [json!(-1), json!("393216"), json!(1.5)] {
        assert!(serde_json::from_value::<Settings>(json!({ "max_output_tokens": value })).is_err());
    }
}

/// A loopback host that serves an optional catalog on `GET` and reports
/// each `POST` body before sending the next scripted response.
fn scripted_host(
    responses: Vec<String>,
    catalog: Option<&str>,
) -> (String, std::sync::mpsc::Receiver<serde_json::Value>) {
    use std::io::{BufRead, Read, Write};
    let catalog = match catalog {
        Some(refusal) if refusal.contains("error") => {
            http("401 Unauthorized", "application/json", refusal)
        }
        Some(body) => http("200 OK", "application/json", body),
        None => http("404 Not Found", "application/json", "{}"),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut responses = responses.into_iter();
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(stream);
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let reply = if first.starts_with("POST") {
                let _ = sent.send(serde_json::from_slice(&body).unwrap_or_default());
                responses.next().unwrap_or_default()
            } else {
                catalog.clone()
            };
            let _ = reader.into_inner().write_all(reply.as_bytes());
        }
    });
    (origin, seen)
}

fn http(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

const WINDOW_REFUSAL: &str = r#"{"error":{"message":"This model configuration accepts at most 1048576 combined input and output tokens. However, your request has 700010 input tokens and asks for 393216 output tokens (1093226 tokens total). Please reduce the input length or requested output length.","type":"invalid_request_error"}}"#;

async fn stream_against(responses: Vec<String>) -> (Result<Response>, Vec<serde_json::Value>) {
    stream_with_limit(responses, Some(393_216), None).await
}

async fn stream_with_limit(
    responses: Vec<String>,
    max_output_tokens: Option<u64>,
    catalog: Option<&str>,
) -> (Result<Response>, Vec<serde_json::Value>) {
    let (origin, seen) = scripted_host(responses, catalog);
    let mut provider = DeepSeek::from_settings(Settings {
        base_url: Some(format!("{origin}/v1/openai")),
        api_key: Some("synthetic-key".into()),
        max_output_tokens,
        ..Settings::default()
    })
    .unwrap();
    provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    let result = provider
        .stream(
            Request {
                conversation_id: None,
                model: "deepseek-ai/DeepSeek-V4.1-Flash",
                effort: Some("high"),
                system: "s",
                items: &[bruh_core::Item::user("hi")],
                tools: &[],
                output: Default::default(),
            },
            &tx,
        )
        .await;
    (result, seen.try_iter().collect())
}

#[tokio::test]
async fn a_refused_catalog_is_reported_and_a_loaded_one_clears_it() {
    let provider = |catalog| {
        let (origin, _) = scripted_host(Vec::new(), catalog);
        let mut provider = DeepSeek::new()
            .with_base_url(origin)
            .with_api_key("synthetic-key");
        provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
        provider
    };
    let refused = provider(Some(
        r#"{"error":{"message":"synthetic-key was revoked"}}"#,
    ));
    assert_eq!(refused.catalog_error(), None);
    assert_eq!(refused.models().await, [refused.default_model()]);
    let error = refused.catalog_error().unwrap();
    assert!(error.contains("API key refused (401"), "{error}");
    assert!(error.ends_with(" was revoked"), "{error}");
    assert!(!error.contains("synthetic-key"), "{error}");
    let refused = refused.with_base_url(provider(Some(r#"{"data":[{"id":"m"}]}"#)).base_url);
    assert_eq!(refused.models().await, ["m"]);
    assert_eq!(refused.catalog_error(), None);
}

#[tokio::test]
async fn a_window_refusal_is_sent_again_once_without_the_limit() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    );
    let (result, bodies) = stream_against(vec![
        http("400 Bad Request", "application/json", WINDOW_REFUSAL),
        http("200 OK", "text/event-stream", sse),
    ])
    .await;
    assert_eq!(result.unwrap().usage.output, 3);
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["max_tokens"], 393_216);
    assert_eq!(bodies[0]["reasoning_effort"], "high");
    assert!(bodies[1].get("max_tokens").is_none());
    let mut first = bodies[0].clone();
    first.as_object_mut().unwrap().remove("max_tokens");
    assert_eq!(first, bodies[1], "nothing else changes");
}

#[tokio::test]
async fn a_second_refusal_and_other_400s_are_terminal() {
    let (result, bodies) = stream_against(vec![
        http("400 Bad Request", "application/json", WINDOW_REFUSAL),
        http("400 Bad Request", "application/json", WINDOW_REFUSAL),
    ])
    .await;
    assert!(format!("{:#}", result.err().unwrap()).contains("combined input and output"));
    assert_eq!(bodies.len(), 2);

    let (result, bodies) = stream_against(vec![http(
        "400 Bad Request",
        "application/json",
        r#"{"error":{"message":"bad tool schema"}}"#,
    )])
    .await;
    assert!(result.is_err());
    assert_eq!(bodies.len(), 1);
}

const COMPLETE_SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn the_default_budget_is_sent_and_removed_only_on_window_refusal() {
    let refusal = r#"{"error":{"message":"This model's maximum context length is 1048576 tokens. However, you requested 1128000 tokens (1000000 in the messages, 128000 in the completion)."}}"#;
    let (result, bodies) = stream_with_limit(
        vec![
            http("400 Bad Request", "application/json", refusal),
            http("200 OK", "text/event-stream", COMPLETE_SSE),
        ],
        None,
        None,
    )
    .await;
    result.unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["max_tokens"], 128_000);
    assert!(bodies[1].get("max_tokens").is_none());
}

#[tokio::test]
async fn configured_budgets_are_sent_up_to_the_catalog_limit() {
    let catalog =
        r#"{"data":[{"id":"deepseek-ai/DeepSeek-V4.1-Flash","max_output_tokens":65536}]}"#;
    for (configured, expected) in [
        (None, 65_536),
        (Some(32_000), 32_000),
        (Some(393_216), 65_536),
    ] {
        let (result, bodies) = stream_with_limit(
            vec![http("200 OK", "text/event-stream", COMPLETE_SSE)],
            configured,
            Some(catalog),
        )
        .await;
        result.unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["max_tokens"], expected);
    }
}

#[tokio::test]
async fn the_window_text_in_another_status_is_not_resent() {
    let (result, bodies) = stream_against(vec![http(
        "422 Unprocessable Entity",
        "application/json",
        WINDOW_REFUSAL,
    )])
    .await;
    assert!(result.is_err());
    assert_eq!(bodies.len(), 1);
}

#[tokio::test]
async fn an_openai_style_window_refusal_is_resent_once() {
    let refusal = r#"{"error":{"message":"This model's maximum context length is 1048576 tokens. However, you requested 1093226 tokens (700010 in the messages, 393216 in the completion).","type":"invalid_request_error"}}"#;
    let (result, bodies) = stream_against(vec![
        http("400 Bad Request", "application/json", refusal),
        http("400 Bad Request", "application/json", refusal),
    ])
    .await;
    assert!(result.is_err());
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].get("max_tokens").is_none());
}
