use super::tests::{fixture, run};
use super::*;

#[tokio::test]
async fn preview_is_read_only_for_saved_input_and_has_safe_private_local_file() {
    let (dir, store) = fixture();
    let store = store.with_preview_origin("http://127.0.0.1:7777/".into());
    let definition = store
        .publish(&dir.path().join("index.html"), "Inspect view".into())
        .unwrap();
    let rendered = run(&store, dir.path(), json!({"action":"render","id":definition.id,"data":{"text":"</script><script>parent.injected = true</script>","items":[1,2]}})).await;
    let reference: Value = serde_json::from_str(&rendered.text).unwrap();
    let instance = reference["instance"].as_str().unwrap();
    let original = fs::read(
        store
            .root
            .join("instances")
            .join(format!("{instance}.json")),
    )
    .unwrap();
    let path = format!("/widgets/instances/{instance}");
    assert_eq!(reference["preview_path"], path);
    assert_eq!(
        reference["preview_url"],
        format!("http://127.0.0.1:7777{path}")
    );
    let done = run(
        &store,
        dir.path(),
        json!({"action":"preview","instance":instance}),
    )
    .await;
    assert!(!done.is_error, "{}", done.text);
    let preview: Value = serde_json::from_str(&done.text).unwrap();
    assert!(
        preview.get("kind").is_none(),
        "getting an inspection link must not post another inline widget"
    );
    assert_eq!(preview["preview_path"], path);
    let local = preview["local_preview_url"]
        .as_str()
        .unwrap()
        .strip_prefix("file://")
        .unwrap();
    let html = fs::read_to_string(local).unwrap();
    let payload = html
        .split_once("type=\"application/json\">")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    assert!(!payload.contains('<'));
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["data"]["items"], json!([1, 2]));
    assert_eq!(
        payload["data"]["text"],
        "</script><script>parent.injected = true</script>"
    );
    assert!(payload["frame"].as_str().unwrap().contains("Widget</h1>"));
    assert!(html.contains("sandbox=\"allow-scripts\""));
    assert!(!html.contains("allow-same-origin"));
    assert!(html.contains("connect-src 'none'"));
    assert!(html.contains("event.source !== frame.contentWindow"));
    assert_eq!(
        fs::read(
            store
                .root
                .join("instances")
                .join(format!("{instance}.json"))
        )
        .unwrap(),
        original
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(local).unwrap().permissions().mode() & 0o077, 0);
    }
    assert!(
        run(
            &store,
            dir.path(),
            json!({"action":"preview","instance":"../secret"})
        )
        .await
        .is_error
    );
    assert!(
        run(
            &store,
            dir.path(),
            json!({"action":"preview","instance":Uuid::new_v4().to_string()})
        )
        .await
        .is_error
    );
    fs::remove_file(store.root.join(format!("{}.json", definition.id))).unwrap();
    assert!(
        run(
            &store,
            dir.path(),
            json!({"action":"preview","instance":instance})
        )
        .await
        .is_error
    );
}

#[test]
fn preview_file_url_encodes_private_store_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("with space # and ü");
    let store = Widgets::new(root);
    let definition = Definition {
        id: Uuid::new_v4().to_string(),
        title: "View".into(),
        html: "<p>View</p>".into(),
    };
    fs::write(dir.path().join("index.html"), &definition.html).unwrap();
    let definition = store
        .publish(&dir.path().join("index.html"), definition.title)
        .unwrap();
    let reference = store
        .execute(
            Args::Render {
                id: definition.id,
                data: json!({}),
            },
            dir.path(),
        )
        .unwrap();
    let preview = store
        .preview(reference["instance"].as_str().unwrap())
        .unwrap();
    let url = preview["local_preview_url"].as_str().unwrap();
    assert!(url.starts_with("file:///"));
    assert!(url.contains("with%20space%20%23%20and%20%C3%BC"));
    assert!(!url.contains(' '));
    assert!(!url.contains('#'));
}
