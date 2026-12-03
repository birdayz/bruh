use super::*;

#[tokio::test]
async fn widgets_are_authenticated_and_only_frames_receive_the_isolated_html_policy() {
    let (dir, server, _) = fixture(json!([]));
    let source = dir.path().join("built.html");
    std::fs::write(
        &source,
        "<!doctype html><p>Stored widget</p><script>window.widgetCode = true</script>",
    )
    .unwrap();
    let widget = server
        .widgets
        .publish(&source, "Test widget".into())
        .unwrap();
    let path = format!("/api/widgets/{}", widget.id);
    let metadata = call(&server, request("GET", &path)).await;
    assert_eq!(metadata.status(), StatusCode::OK);
    assert_eq!(metadata.headers()["cache-control"], "no-store");
    assert_eq!(metadata.headers()["x-frame-options"], "DENY");
    assert_eq!(
        body(metadata).await,
        json!({"id":widget.id,"title":"Test widget"})
    );
    let preview_path = format!("/widgets/instances/{}", uuid::Uuid::new_v4());
    let mut unsigned_preview = request("GET", &preview_path);
    unsigned_preview.headers_mut().remove("cookie");
    let shell = call(&server, unsigned_preview).await;
    assert_eq!(shell.status(), StatusCode::OK);
    assert_eq!(shell.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(shell.headers()["cache-control"], "no-store");
    assert_eq!(shell.headers()["x-frame-options"], "DENY");
    for invalid in [
        "/widgets/instances/not-a-uuid",
        "/widgets/instances/",
        "/widgets/instances/../secret",
    ] {
        assert_eq!(
            call(&server, request("GET", invalid)).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    let frame_path = format!("{path}/frame");
    let frame = call(&server, request("GET", &frame_path)).await;
    assert_eq!(frame.status(), StatusCode::OK);
    assert_eq!(frame.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(frame.headers()["cache-control"], "no-store");
    assert_eq!(frame.headers()["x-content-type-options"], "nosniff");
    assert_eq!(frame.headers()["referrer-policy"], "no-referrer");
    assert_eq!(frame.headers()["x-frame-options"], "SAMEORIGIN");
    let csp = frame.headers()["content-security-policy"].to_str().unwrap();
    assert_eq!(csp, crate::widgets::FRAME_CSP);
    assert!(csp.contains("sandbox allow-scripts"));
    assert!(!csp.contains("allow-same-origin"));
    assert!(csp.contains("connect-src 'none'"));
    assert!(csp.contains("frame-ancestors 'self'"));
    assert!(
        frame.headers()["permissions-policy"]
            .to_str()
            .unwrap()
            .contains("camera=()")
    );
    let html = String::from_utf8(
        frame
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Stored widget"));
    assert!(html.contains("bruh-widget:ready"));
    let app = call(&server, request("GET", "/")).await;
    let csp = app.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("frame-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("script-src 'unsafe-inline'"));
    assert_eq!(app.headers()["x-frame-options"], "DENY");
    for path in [
        &path,
        &frame_path,
        "/api/widget-instances/12345678-1234-1234-1234-123456789012",
    ] {
        let mut unsigned = request("GET", path);
        unsigned.headers_mut().remove("cookie");
        assert_eq!(
            call(&server, unsigned).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let mut hostile = request("GET", path);
        hostile
            .headers_mut()
            .insert("host", HeaderValue::from_static("evil.example"));
        assert_eq!(call(&server, hostile).await.status(), StatusCode::FORBIDDEN);
    }
    for path in [
        "/api/widgets/not-a-uuid/frame",
        "/api/widgets/..%2Fsecret",
        "/api/widget-instances/not-a-uuid",
    ] {
        let missing = call(&server, request("GET", path)).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(missing.headers()["x-frame-options"], "DENY");
        assert!(
            !missing.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("sandbox")
        );
    }
    // Sandboxed widget fetch/write attempts carry an opaque Origin, not the
    // parent's authenticated same-origin authority.
    let mut opaque = rpc_request("Stop", json!({"conversation":"any"}));
    opaque
        .headers_mut()
        .insert("origin", HeaderValue::from_static("null"));
    assert_eq!(call(&server, opaque).await.status(), StatusCode::FORBIDDEN);
    server.close().await;
}

#[tokio::test]
async fn widget_instance_route_returns_original_input_not_executable_html() {
    let (dir, server, _) = fixture(json!([]));
    let source = dir.path().join("widget.html");
    std::fs::write(&source, "<h1>View</h1>").unwrap();
    let widget = server.widgets.publish(&source, "View".into()).unwrap();
    let input =
        json!({"text":"</script><script>not executable</script>","large":"x".repeat(250_000)});
    let ToolOut::Done(done) = server
        .widgets
        .run(
            json!({"action":"render","id":widget.id,"data":input}),
            &ToolCtx {
                cwd: dir.path().into(),
            },
        )
        .await
    else {
        panic!()
    };
    assert!(!done.is_error, "{}", done.text);
    let reference: Value = serde_json::from_str(&done.text).unwrap();
    let path = format!(
        "/api/widget-instances/{}",
        reference["instance"].as_str().unwrap()
    );
    let response = call(&server, request("GET", &path)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    assert_eq!(
        body(response).await,
        json!({"kind":"widget","id":widget.id,"title":"View","data":input})
    );
    let frame = call(
        &server,
        request("GET", &format!("/api/widgets/{}/frame", widget.id)),
    )
    .await;
    let html = String::from_utf8(
        frame
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("not executable"));
    server.close().await;
}
