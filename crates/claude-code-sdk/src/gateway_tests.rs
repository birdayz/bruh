use super::*;

/// A gateway that wants the helper's key, when there is a helper.
fn gateway(base_url: Option<String>, command: Vec<String>) -> Result<Gateway> {
    let headers = if command.is_empty() {
        BTreeMap::new()
    } else {
        [("X-Gateway-Key".into(), "{api_key}".into())].into()
    };
    Gateway::new(base_url, command, &headers)
}

fn helper(script: &str) -> Gateway {
    gateway(
        Some("https://gateway.invalid/v1".into()),
        vec!["/bin/sh".into(), "-c".into(), script.into()],
    )
    .unwrap()
}

#[test]
fn settings_validate_without_echoing_sensitive_values() {
    for url in [
        "",
        "relative",
        "https:host",
        "file:///host",
        "https://",
        "https://user:secret@host",
        "https://@host",
        "https://host?secret",
        "https://host/#secret",
        "https://host/\nsecret",
    ] {
        let error = gateway(Some(url.into()), vec![]).err().unwrap();
        assert_eq!(
            error.to_string(),
            "claude-code-sdk: invalid gateway base_url"
        );
    }
    for url in [
        "http://localhost:8080",
        "https://host/path",
        "http://[::1]:8080/path@name",
    ] {
        assert!(gateway(Some(url.into()), vec![]).is_ok());
    }
    assert!(gateway(None, vec!["secret-program".into()]).is_err());
    for command in [
        vec!["".into()],
        vec!["program".into(), "".into()],
        vec!["secret\0program".into()],
    ] {
        let error = gateway(Some("https://host".into()), command).err().unwrap();
        assert_eq!(
            error.to_string(),
            "claude-code-sdk: api_key_command requires nonempty argv"
        );
    }
}

#[tokio::test]
async fn helper_accepts_trimmed_key_and_literal_argv() {
    assert_eq!(
        helper("printf '  gateway-secret\n'")
            .key(KEY_TIMEOUT)
            .await
            .unwrap()
            .as_deref(),
        Some("gateway-secret")
    );
    let gateway = gateway(
        Some("https://host".into()),
        vec![
            "/usr/bin/printf".into(),
            "%s".into(),
            "$(touch should-not-exist);literal".into(),
        ],
    )
    .unwrap();
    assert_eq!(
        gateway.key(KEY_TIMEOUT).await.unwrap().as_deref(),
        Some("$(touch should-not-exist);literal")
    );
    assert!(Gateway::default().key(KEY_TIMEOUT).await.unwrap().is_none());
}

#[tokio::test]
async fn helper_failures_are_bounded_and_never_disclose_details() {
    for script in [
        "printf secret; printf stderr-secret >&2; exit 1",
        "printf ' '",
        "printf 'secret\r\nheader: value'",
        r"printf '\377'",
        "head -c 8193 /dev/zero",
    ] {
        let error = helper(script).key(KEY_TIMEOUT).await.unwrap_err();
        assert_eq!(format!("{error:#}"), HELPER_ERROR);
    }
    let missing = gateway(
        Some("https://host".into()),
        vec!["/missing/secret-program".into(), "secret-arg".into()],
    )
    .unwrap();
    // Debug includes an optional backtrace. Compare the entire error chain
    // and still check that the debug rendering discloses neither argument.
    let error = missing.key(KEY_TIMEOUT).await.unwrap_err();
    assert_eq!(format!("{error:#}"), HELPER_ERROR);
    let debug = format!("{error:?}");
    assert!(!debug.contains("secret-program") && !debug.contains("secret-arg"));
    assert_eq!(
        helper("exec sleep 30")
            .key(Duration::from_millis(30))
            .await
            .unwrap_err()
            .to_string(),
        HELPER_ERROR
    );
    assert_eq!(
        helper(r"head -c 8192 /dev/zero | tr '\000' x")
            .key(KEY_TIMEOUT)
            .await
            .unwrap()
            .unwrap()
            .len(),
        8192
    );
}

#[tokio::test]
async fn one_transient_helper_failure_is_retried_once() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let flaky = helper(&format!(
        "if [ -e '{0}' ]; then printf second-key; else touch '{0}'; exit 1; fi",
        marker.display()
    ));
    let mut child = Command::new("true");
    flaky.apply(&mut child, None).await.unwrap();
    let headers = child
        .as_std()
        .get_envs()
        .find(|(name, _)| *name == "ANTHROPIC_CUSTOM_HEADERS")
        .and_then(|(_, value)| value)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(headers.ends_with("x-gateway-key: second-key"), "{headers}");
    let broken = helper("exit 1");
    let error = broken
        .apply(&mut Command::new("true"), None)
        .await
        .unwrap_err();
    assert_eq!(format!("{error:#}"), HELPER_ERROR);
}

#[test]
fn explicit_route_preserves_native_environment_and_merges_gateway_header() {
    const CHILD: &str = "BRUH_SDK_GATEWAY_ENV_TEST";
    const AMBIENT_HEADERS: &str = "Other-Header: retained\nx-gateway-key: stale\nAuthorization: native\nX-GATEWAY-KEY: duplicate";
    const OVERRIDES: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
        "AWS_ENDPOINT_URL_BEDROCK_RUNTIME",
    ];
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "gateway::tests::explicit_route_preserves_native_environment_and_merges_gateway_header",
            ])
            .env(CHILD, "1")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "native-oauth")
            .env("CLAUDE_CONFIG_DIR", "/native/config");
        for name in OVERRIDES {
            child.env(name, "ambient-conflict");
        }
        child.env("ANTHROPIC_CUSTOM_HEADERS", AMBIENT_HEADERS);
        let result = child.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for configured in [false, true] {
            let gateway = if configured {
                helper("printf gateway-secret")
            } else {
                Gateway::default()
            };
            let mut child = Command::new("/usr/bin/env");
            gateway.apply(&mut child, None).await.unwrap();
            let header = child
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == "ANTHROPIC_CUSTOM_HEADERS");
            if configured {
                assert_eq!(
                    header.unwrap().1.unwrap(),
                    "Other-Header: retained\nAuthorization: native\nx-gateway-key: gateway-secret"
                );
            } else {
                assert!(header.is_none());
            }
            let output = child.output().await.unwrap();
            let env = String::from_utf8(output.stdout).unwrap();
            let env: std::collections::HashMap<_, _> = env
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            assert_eq!(env.get("CLAUDE_CODE_OAUTH_TOKEN"), Some(&"native-oauth"));
            assert_eq!(env.get("CLAUDE_CONFIG_DIR"), Some(&"/native/config"));
            for name in OVERRIDES {
                let expected = if !configured {
                    Some(&"ambient-conflict")
                } else {
                    match *name {
                        "ANTHROPIC_BASE_URL" => Some(&"https://gateway.invalid/v1"),
                        _ => Some(&"ambient-conflict"),
                    }
                };
                assert!(env.get(name) == expected, "environment mismatch for {name}");
            }
        }
        let mut child = Command::new("/usr/bin/env");
        gateway(Some("http://localhost:8080".into()), vec![])
            .unwrap()
            .apply(&mut child, None)
            .await
            .unwrap();
        let output = child.output().await.unwrap();
        let env = String::from_utf8(output.stdout).unwrap();
        assert!(env.contains(&format!("ANTHROPIC_CUSTOM_HEADERS={AMBIENT_HEADERS}\n")));
    });
}

fn counted_helper(directory: &std::path::Path, first_action: &str) -> Gateway {
    let script = directory.join("helper.sh");
    std::fs::write(
        &script,
        format!(
            "if [ ! -f \"$1\" ]; then\n  printf 'called\\n' >> \"$1\"\n  {first_action}\nelse\n  printf 'called\\n' >> \"$1\"\nfi\nprintf gateway-secret\n"
        ),
    )
    .unwrap();
    gateway(
        Some("https://gateway.invalid".into()),
        vec![
            "/bin/sh".into(),
            script.to_string_lossy().into_owned(),
            directory.join("calls").to_string_lossy().into_owned(),
        ],
    )
    .unwrap()
}

#[tokio::test]
async fn concurrent_startups_share_one_key_and_instances_are_independent() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = std::sync::Arc::new(counted_helper(directory.path(), "sleep 0.05"));
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let gateway = gateway.clone();
        tasks.push(tokio::spawn(async move {
            gateway.key(KEY_TIMEOUT).await.unwrap()
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().as_deref(), Some("gateway-secret"));
    }
    assert_eq!(
        std::fs::read_to_string(directory.path().join("calls")).unwrap(),
        "called\n"
    );
    let other = counted_helper(directory.path(), "exit 1");
    assert_eq!(
        other.key(KEY_TIMEOUT).await.unwrap().as_deref(),
        Some("gateway-secret")
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("calls")).unwrap(),
        "called\ncalled\n"
    );
}

#[tokio::test]
async fn expired_key_is_refreshed() {
    let directory = tempfile::tempdir().unwrap();
    let gateway = counted_helper(directory.path(), ":");
    gateway.key(KEY_TIMEOUT).await.unwrap();
    gateway.cached_key.lock().await.as_mut().unwrap().0 = Instant::now() - KEY_TTL;
    gateway.key(KEY_TIMEOUT).await.unwrap();
    gateway.key(KEY_TIMEOUT).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.path().join("calls")).unwrap(),
        "called\ncalled\n"
    );
}

#[tokio::test]
async fn failed_timed_out_and_cancelled_helpers_are_not_cached() {
    for mode in ["failure", "timeout", "cancel"] {
        let directory = tempfile::tempdir().unwrap();
        let gateway = counted_helper(
            directory.path(),
            if mode == "failure" {
                "exit 1"
            } else {
                "exec sleep 30"
            },
        );
        if mode == "cancel" {
            let attempt = gateway.key(KEY_TIMEOUT);
            tokio::pin!(attempt);
            loop {
                tokio::select! {
                    result = &mut attempt => panic!("helper unexpectedly completed: {result:?}"),
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {
                        if directory.path().join("calls").exists() {
                            break;
                        }
                    }
                }
            }
        } else {
            assert!(gateway.key(Duration::from_millis(100)).await.is_err());
        }
        assert!(gateway.cached_key.lock().await.is_none());
        assert_eq!(
            gateway.key(KEY_TIMEOUT).await.unwrap().as_deref(),
            Some("gateway-secret")
        );
        gateway.key(KEY_TIMEOUT).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(directory.path().join("calls")).unwrap(),
            "called\ncalled\n"
        );
    }
}

#[tokio::test]
async fn extra_headers_follow_the_shared_rules_and_need_no_route() {
    let headers = BTreeMap::from([
        ("X-Session".into(), "bruh-{conversation_id}".into()),
        ("X-Team".into(), "core".into()),
    ]);
    let plain = Gateway::new(None, Vec::new(), &headers).unwrap();
    for (conversation, expected) in [
        (None, "x-team: core"),
        (Some("c1"), "x-session: bruh-c1\nx-team: core"),
    ] {
        let mut child = Command::new("true");
        plain.route(conversation).apply(&mut child).await.unwrap();
        let env: std::collections::HashMap<_, _> = child.as_std().get_envs().collect();
        let value = env[std::ffi::OsStr::new("ANTHROPIC_CUSTOM_HEADERS")].unwrap();
        assert!(value.to_str().unwrap().ends_with(expected), "{value:?}");
        assert!(!env.contains_key(std::ffi::OsStr::new("ANTHROPIC_BASE_URL")));
    }
    for (name, value) in [
        ("x-api-key", "mine"),
        ("X-Team", "{unknown}"),
        ("X-Gateway-Key", "{api_key}"),
    ] {
        let headers = BTreeMap::from([(name.into(), value.into())]);
        let error = Gateway::new(None, Vec::new(), &headers).err().unwrap();
        assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
    }
    let route = Some("https://gateway.invalid".into());
    let error = Gateway::new(route, vec!["true".into()], &BTreeMap::new())
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("{api_key}"), "{error:#}");
}
