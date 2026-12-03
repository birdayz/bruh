use super::*;
use bruh_core::tool::OutputKind;

pub(super) async fn run(store: &Widgets, cwd: &Path, args: Value) -> Done {
    match store.run(args, &ToolCtx { cwd: cwd.into() }).await {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(_) => panic!("widgets are immediate"),
    }
}

pub(super) fn fixture() -> (tempfile::TempDir, Widgets) {
    let dir = tempfile::tempdir().unwrap();
    let store = Widgets::new(dir.path().join("web-widgets"));
    fs::write(
        dir.path().join("index.html"),
        "<!doctype html><h1>Widget</h1><script>window.test = true</script>",
    )
    .unwrap();
    (dir, store)
}

#[tokio::test]
async fn publish_once_reuse_with_large_inputs_and_reopen_without_html_in_results() {
    let (dir, store) = fixture();
    let published = run(
        &store,
        dir.path(),
        json!({"action":"publish", "path":"index.html", "title":"Reusable view"}),
    )
    .await;
    assert!(!published.is_error, "{}", published.text);
    assert_eq!(published.output_kind, OutputKind::Json);
    let definition: Value = serde_json::from_str(&published.text).unwrap();
    let id = definition["id"].as_str().unwrap();
    assert_eq!(definition["title"], "Reusable view");
    assert!(definition.get("html").is_none());
    let data = json!({"rows": "a".repeat(250_000), "hostile":"</script><script>not_code</script>", "nested":{"ok":true}});
    let first = run(
        &store,
        dir.path(),
        json!({"action":"render", "id":id, "data":data}),
    )
    .await;
    assert!(!first.is_error, "{}", first.text);
    assert!(
        first.text.len() < 4096,
        "must fit a nested execution call's result cap"
    );
    let first: Value = serde_json::from_str(&first.text).unwrap();
    assert_eq!(first["kind"], "widget");
    assert!(first.get("data").is_none());
    let second = run(
        &store,
        dir.path(),
        json!({"action":"render", "id":id, "data":{"rows":[2]}}),
    )
    .await;
    let second: Value = serde_json::from_str(&second.text).unwrap();
    assert_ne!(first["instance"], second["instance"]);
    let reopened = Widgets::new(store.root.clone());
    assert_eq!(
        reopened
            .instance(first["instance"].as_str().unwrap())
            .unwrap()["data"],
        data
    );
    assert_eq!(
        reopened
            .instance(second["instance"].as_str().unwrap())
            .unwrap()["data"],
        json!({"rows":[2]})
    );
    assert!(reopened.get(id).unwrap().html.contains("<h1>Widget</h1>"));
    let list = run(&reopened, dir.path(), json!({"action":"list"})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&list.text).unwrap()["widgets"],
        json!([definition])
    );
    fs::remove_file(store.root.join(format!("{id}.json"))).unwrap();
    assert!(
        run(
            &store,
            dir.path(),
            json!({"action":"render","id":id,"data":{}})
        )
        .await
        .is_error
    );
    assert_eq!(
        reopened
            .instance(first["instance"].as_str().unwrap())
            .unwrap()["id"],
        id
    );
}

#[tokio::test]
async fn rejects_bad_arguments_ids_titles_input_and_builds_as_tool_failures() {
    let (dir, store) = fixture();
    assert_eq!(store.list().unwrap(), json!({"widgets":[]}));
    for args in [
        json!({"action":"publish","path":"missing.html","title":"View"}),
        json!({"action":"publish","path":"index.html","title":"  "}),
        json!({"action":"publish","path":"index.html","title":"line\nbreak"}),
        json!({"action":"publish","path":"index.html","title":"x".repeat(121)}),
        json!({"action":"publish","path":".","title":"Directory"}),
        json!({"action":"render","id":"../secret","data":{}}),
        json!({"action":"render","id":Uuid::new_v4().to_string(),"data":{}}),
        json!({"action":"list","unexpected":true}),
        json!({"action":"delete"}),
    ] {
        assert!(
            run(&store, dir.path(), args.clone()).await.is_error,
            "{args}"
        );
    }
    let definition = store
        .publish(&dir.path().join("index.html"), "Title".into())
        .unwrap();
    for data in [
        json!(null),
        json!([]),
        json!(42),
        json!({"huge":"x".repeat(MAX_INPUT)}),
    ] {
        assert!(
            run(
                &store,
                dir.path(),
                json!({"action":"render","id":definition.id,"data":data})
            )
            .await
            .is_error
        );
    }
    for bytes in [vec![b'x'; MAX_HTML + 1], vec![0xff], vec![b' '; 10]] {
        fs::write(dir.path().join("bad.html"), bytes).unwrap();
        assert!(
            store
                .publish(&dir.path().join("bad.html"), "Title".into())
                .is_err()
        );
    }
    for id in [
        "../secret",
        "/secret",
        "..",
        "abc",
        "123456781234123412341234567890ab",
        "12345678-1234-1234-1234-1234567890AB",
    ] {
        assert!(store.get(id).is_err(), "{id}");
        assert!(store.instance(id).is_err(), "{id}");
    }
    let instance = Uuid::new_v4().to_string();
    fs::create_dir_all(store.root.join("instances")).unwrap();
    fs::write(
        store
            .root
            .join("instances")
            .join(format!("{instance}.json")),
        "{}",
    )
    .unwrap();
    assert!(store.instance(&instance).is_err());
    assert_eq!(
        store.list().unwrap()["widgets"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn quotas_are_atomic_across_concurrent_store_writers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let jobs: Vec<_> = (0..12)
        .map(|_| {
            let root = root.clone();
            std::thread::spawn(move || {
                save_snapshot(&root, &Uuid::new_v4().to_string(), b"{}", 4, 100, "json")
            })
        })
        .collect();
    let succeeded = jobs
        .into_iter()
        .map(|job| job.join().unwrap())
        .filter(Result::is_ok)
        .count();
    assert_eq!(succeeded, 4);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 5); // four complete files and the lock
    let error = save_snapshot(
        &root,
        &Uuid::new_v4().to_string(),
        b"a lot more data",
        20,
        8,
        "json",
    )
    .unwrap_err();
    assert!(error.to_string().contains("storage is full"));
    assert!(!fs::read_dir(&root).unwrap().any(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "tmp")
    }));
}

#[test]
fn builds_are_immutable_and_frame_bootstrap_never_contains_instance_input() {
    let (dir, store) = fixture();
    let first = store
        .publish(&dir.path().join("index.html"), "Original".into())
        .unwrap();
    fs::write(dir.path().join("index.html"), "<h1>New build</h1>").unwrap();
    let second = store
        .publish(&dir.path().join("index.html"), "New version".into())
        .unwrap();
    assert_ne!(first.id, second.id);
    assert!(store.get(&first.id).unwrap().html.contains("Widget"));
    assert!(store.get(&second.id).unwrap().html.contains("New build"));
    let html = frame(&first);
    assert!(html.starts_with("<!doctype html><script>"));
    assert!(html.find("bruhWidget").unwrap() < html.find("<h1>Widget").unwrap());
    assert!(html.contains("event.source !== parent"));
    assert!(html.contains("bruh-widget:ready"));
    assert!(!html.contains("\"data\":"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&store.root).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(
            fs::metadata(store.root.join(format!("{}.json", first.id)))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
}
