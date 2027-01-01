use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn settings(base: &str) -> Settings {
    Settings {
        base_url: Some(base.into()),
        api_key_command: vec!["printf".into(), "%s\n".into(), "fixture-gateway-key".into()],
        extra_headers: gateway_header(),
        ..Settings::default()
    }
}

fn gateway_header() -> std::collections::BTreeMap<String, String> {
    [("x-gateway-key".into(), "{api_key}".into())].into()
}

#[test]
fn gateway_settings_validate_and_are_instance_local() {
    for base in [
        "",
        "/relative",
        "ftp://example.com",
        "https:host",
        "https://example.com/\npath",
        " https://example.com",
        "https://user@example.com",
        "https://@example.com",
        "https://example.com/?a",
        "https://example.com/#f",
    ] {
        assert!(Codex::from_settings(settings(base)).is_err(), "{base}");
    }
    for command in [vec!["".into()], vec!["printf".into(), "bad\0arg".into()]] {
        let mut config = settings("https://example.com");
        config.api_key_command = command;
        assert!(Codex::from_settings(config).is_err());
    }
    assert!(
        Codex::from_settings(Settings {
            api_key_command: vec!["printf".into()],
            ..Settings::default()
        })
        .is_err()
    );
    for client in [ClientBackend::Native, ClientBackend::Upstream] {
        let mut config = settings("https://example.com/llm/v1/providers/name/");
        config.client = client;
        let provider = Codex::from_settings(config.clone()).unwrap();
        assert_eq!(provider.transport, TransportMode::Http);
        assert_eq!(
            provider.endpoint,
            "https://example.com/llm/v1/providers/name/responses"
        );
        assert_eq!(
            provider.models_endpoint,
            "https://example.com/llm/v1/providers/name/models"
        );
        config.transport = TransportMode::Websocket;
        assert!(Codex::from_settings(config).is_err());
    }
    let direct = Codex::new();
    assert!(!direct.routed);
    assert!(direct.api_key_command.is_empty());
    assert_eq!(direct.endpoint, ENDPOINT);
    let defaults: Settings = serde_json::from_str("{}").unwrap();
    assert!(defaults.base_url.is_none());
    assert!(defaults.api_key_command.is_empty());
}

#[tokio::test]
async fn helper_errors_are_bounded_and_do_not_expose_output_or_argv() {
    for command in [
        vec!["/nonexistent-secret-helper", "secret-argument"],
        vec!["false", "secret-argument"],
        vec!["printf", "%s", ""],
        vec!["printf", "%s", "secret\nsecond-line"],
        vec!["printf", "%b", "\\377"],
        vec!["head", "-c", "16385", "/dev/zero"],
        vec!["sleep", "10"],
    ] {
        let command: Vec<String> = command.into_iter().map(String::from).collect();
        let error = gateway::key_with_timeout(&command, Duration::from_millis(100))
            .await
            .unwrap_err();
        let error = format!("{error:#?}");
        assert!(!error.contains("secret"), "{error}");
        assert!(!error.contains("16385"), "{error}");
    }
    let codex = Codex::from_settings(settings("https://example.com")).unwrap();
    let headers = codex.extra_headers(None).await.unwrap().map;
    assert_eq!(headers["x-gateway-key"], "fixture-gateway-key");
    assert!(headers["x-gateway-key"].is_sensitive());
    assert!(gateway::key(&[]).await.unwrap().is_none());
}

#[tokio::test]
async fn gateway_routes_both_http_clients_and_catalog_with_both_credentials() {
    for (client, failure_status) in [
        (ClientBackend::Native, 500),
        (ClientBackend::Upstream, 500),
        (ClientBackend::Native, 401),
        (ClientBackend::Upstream, 401),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "http://{}/llm/v1/providers/name",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            for (catalog, path) in [
                (
                    true,
                    "get /llm/v1/providers/name/models?client_version=999.0.0 ",
                ),
                (false, "post /llm/v1/providers/name/responses "),
                (false, "post /llm/v1/providers/name/images/generations "),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut chunk = [0; 8192];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                    if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&bytes).to_lowercase();
                assert!(request.starts_with(path), "{request}");
                assert!(request.contains("authorization: bearer fixture-native-token\r\n"));
                assert!(request.contains("chatgpt-account-id: fixture-account\r\n"));
                assert!(request.contains("x-gateway-key: fixture-gateway-key\r\n"));
                let (status, body) = if catalog {
                    (
                        200,
                        r#"{"models":[{"slug":"gpt-fixture","context_window":32000}]}"#,
                    )
                } else {
                    (failure_status, "{}")
                };
                stream.write_all(format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"tokens":{"access_token":"fixture-native-token","account_id":"fixture-account"}}"#,
        )
        .unwrap();
        let mut config = settings(&base);
        config.client = client;
        config.auth_path = Some(path);
        let calls = dir.path().join("helper-calls");
        config.api_key_command = counting_helper(&calls, "");
        let codex = Codex::from_settings(config).unwrap();
        assert_eq!(codex.models().await, ["gpt-fixture"]);
        let (tx, _rx) = bruh_core::event::channel();
        assert!(
            codex
                .stream(
                    Request {
                        model: "gpt-fixture",
                        conversation_id: None,
                        output: Default::default(),
                        effort: None,
                        system: "",
                        items: &[],
                        tools: &[]
                    },
                    &tx
                )
                .await
                .is_err()
        );
        codex.ready().unwrap();
        assert!(
            codex
                .generate_image("fixture", &[], "1:1", None)
                .await
                .is_err()
        );
        codex.ready().unwrap();
        server.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap().lines().count(),
            if failure_status == 401 { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn gateway_helper_failure_prevents_network_and_never_becomes_a_client_default() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::write(
        &path,
        r#"{"tokens":{"access_token":"fixture-native-token","account_id":"fixture-account"}}"#,
    )
    .unwrap();
    for client in [ClientBackend::Native, ClientBackend::Upstream] {
        let mut config = settings(&base);
        config.auth_path = Some(path.clone());
        config.client = client;
        config.api_key_command = vec!["/nonexistent-secret-helper".into()];
        let codex = Codex::from_settings(config).unwrap();
        assert!(codex.fetch_catalog().await.is_err());
        let (tx, _rx) = bruh_core::event::channel();
        assert!(
            codex
                .stream(
                    Request {
                        model: "gpt-fixture",
                        conversation_id: None,
                        output: Default::default(),
                        effort: None,
                        system: "",
                        items: &[],
                        tools: &[]
                    },
                    &tx
                )
                .await
                .is_err()
        );
        assert!(
            codex
                .generate_image("fixture", &[], "1:1", None)
                .await
                .is_err()
        );
        assert!(
            codex
                .http
                .post("https://auth.openai.com/oauth/token")
                .build()
                .unwrap()
                .headers()
                .get("x-gateway-key")
                .is_none()
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn gateway_redirects_are_not_followed() {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect = format!("http://{}/secret", target.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 8192];
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0);
        stream.write_all(format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    });
    let codex = Codex::from_settings(settings(&base)).unwrap();
    let headers = codex.extra_headers(None).await.unwrap().map;
    let response = codex
        .http
        .get(&codex.models_endpoint)
        .headers(headers)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 307);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), target.accept())
            .await
            .is_err()
    );
}

fn counting_helper(path: &std::path::Path, before_output: &str) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        format!("echo call >> \"$1\"; {before_output} printf '%s' fixture-gateway-key"),
        "helper".into(),
        path.to_str().unwrap().into(),
    ]
}

#[tokio::test]
async fn gateway_key_cache_singleflight_expiry_and_instance_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let command = counting_helper(&calls, "sleep 0.05;");
    let cache = gateway::KeyCache::default();
    let (first, second, third) = tokio::join!(
        cache.key(&command),
        cache.key(&command),
        cache.key(&command)
    );
    for key in [first, second, third] {
        assert!(key.unwrap().unwrap().is_sensitive());
    }
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
    cache.expire().await;
    cache.key(&command).await.unwrap();
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
    gateway::KeyCache::default().key(&command).await.unwrap();
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 3);
}

#[tokio::test]
async fn gateway_key_cache_retries_failures_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let cache = gateway::KeyCache::default();
    let command = counting_helper(&calls, "exit 1;");
    for _ in 0..2 {
        assert!(cache.key(&command).await.is_err());
    }
    let slow = counting_helper(&calls, "sleep 30;");
    tokio::select! {
        key = cache.key(&slow) => panic!("the helper finished: {key:?}"),
        // Cancel it only once it has started.
        () = async {
            while std::fs::read_to_string(&calls).unwrap().lines().count() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    cache.key(&counting_helper(&calls, "")).await.unwrap();
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 4);
}

#[test]
fn extra_headers_validate_and_go_with_the_key_helper() {
    let build = |headers: &[(&str, &str)], command: bool| {
        let mut config = settings("https://example.com");
        config.extra_headers = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        if !command {
            config.api_key_command = Vec::new();
        }
        Codex::from_settings(config).map(|_| ())
    };
    build(&[("x-team", "core")], false).unwrap();
    build(&[("x-gateway-key", "Key {api_key}")], true).unwrap();
    for (headers, command) in [
        (&[("x-gateway-key", "{api_key}")][..], false),
        (&[("x-team", "core")], true),
        (&[("x-team", "{unknown}")], false),
        (&[("Originator", "me")], false),
        (&[("ChatGPT-Account-ID", "me")], false),
        (&[("authorization", "me")], false),
    ] {
        let error = format!("{:#}", build(headers, command).unwrap_err());
        assert!(error.contains("extra_headers"), "{error}");
    }
}

#[tokio::test]
async fn extra_headers_reach_both_clients_and_echoes_of_the_key_are_redacted() {
    for client in [ClientBackend::Native, ClientBackend::Upstream] {
        for conversation in [None, Some("conversation-1")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut chunk = [0; 8192];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&chunk[..n]);
                }
                stream
                    .write_all(
                        b"HTTP/1.1 500 X\r\nX-Gateway-Key: other-secret\r\nX-Echo: got fixture-gateway-key\r\nX-Request-Id: req-1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await
                    .unwrap();
                String::from_utf8_lossy(&bytes).to_lowercase()
            });
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("auth.json");
            std::fs::write(
                &path,
                r#"{"tokens":{"access_token":"fixture-native-token","account_id":"fixture-account"}}"#,
            )
            .unwrap();
            let mut config = settings(&base);
            config.client = client;
            config.auth_path = Some(path);
            config
                .extra_headers
                .insert("X-Session".into(), "bruh-{conversation_id}".into());
            let codex = Codex::from_settings(config).unwrap();
            *codex.models.lock().await = Some(CatalogState {
                entries: Vec::new(),
                fetched_at: Instant::now(),
            });
            let (tx, _rx) = bruh_core::event::channel();
            let error = codex
                .stream(
                    Request {
                        model: "gpt-fixture",
                        conversation_id: conversation,
                        output: Default::default(),
                        effort: None,
                        system: "",
                        items: &[],
                        tools: &[],
                    },
                    &tx,
                )
                .await
                .err()
                .unwrap();
            let request = server.await.unwrap();
            assert!(request.contains("x-gateway-key: fixture-gateway-key\r\n"));
            assert_eq!(
                request.contains("x-session: bruh-conversation-1\r\n"),
                conversation.is_some(),
                "{request}"
            );
            let human = bruh_core::diagnostics::diagnostic_error(&error);
            assert!(human.contains("x-request-id: req-1"), "{human}");
            assert!(!human.contains("other-secret"), "{human}");
            assert!(!human.contains("fixture-gateway-key"), "{human}");
        }
    }
}
