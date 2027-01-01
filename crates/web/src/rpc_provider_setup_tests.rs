use super::*;

/// Records what it is asked to save.
#[derive(Default)]
struct Setup(
    Mutex<Vec<crate::SetupRequest>>,
    tokio::sync::Notify,
    tokio::sync::Notify,
);

#[async_trait::async_trait]
impl crate::ProviderSetup for Setup {
    async fn list(&self) -> pb::GetProviderSetupResponse {
        pb::GetProviderSetupResponse {
            credentials_path: "/home/you/.bruh/credentials.json".into(),
            ..Default::default()
        }
    }
    async fn prepare(
        &self,
        provider: ProviderId,
        install: bool,
    ) -> anyhow::Result<Vec<pb::SetupRequirement>> {
        if provider.kind == "slow" && install {
            struct Pending<'a>(&'a tokio::sync::Notify);
            impl Drop for Pending<'_> {
                fn drop(&mut self) {
                    self.0.notify_one();
                }
            }
            let _guard = Pending(&self.2);
            self.1.notify_one();
            return std::future::pending().await;
        }
        anyhow::ensure!(
            provider == ProviderId::default_instance("shop"),
            "unknown provider"
        );
        Ok(vec![pb::SetupRequirement {
            text: "Local tool".into(),
            met: install,
            ..Default::default()
        }])
    }
    async fn save(&self, request: crate::SetupRequest) -> anyhow::Result<crate::SetupResult> {
        let model = request.model.clone().unwrap_or_else(|| "default".into());
        self.0.lock().unwrap().push(request);
        Ok(crate::SetupResult::Saved(Box::new(pb::SetupSaved {
            model,
            ..Default::default()
        })))
    }
}

#[tokio::test]
async fn a_signed_in_browser_can_list_and_save_a_provider() {
    let (_dir, server, factory) = fixture();
    let providers = http(&server, "ListProviders", json!({})).await.unwrap();
    let mock = json!({"type": "mock", "name": "default"});
    assert_eq!(factory.provider_lists.load(Ordering::SeqCst), 1);
    assert_eq!(providers["providers"][0]["id"], mock);
    assert_eq!(providers["providers"][0]["available"], true);
    assert_ne!(providers["firstRun"], true);
    assert!(http(&server, "GetProviderSetup", json!({})).await.is_err());
    let setup = Arc::new(Setup::default());
    *factory.setup.lock().unwrap() = Some(setup.clone());
    factory.not_ready.store(true, Ordering::SeqCst);
    let providers = http(&server, "ListProviders", json!({})).await.unwrap();
    assert_eq!(factory.provider_lists.load(Ordering::SeqCst), 2);
    assert_eq!(providers["providers"][0]["id"], mock);
    assert_ne!(providers["providers"][0]["available"], true);
    assert_eq!(providers["firstRun"], true);
    let list = http(&server, "GetProviderSetup", json!({})).await.unwrap();
    assert_eq!(list["credentialsPath"], "/home/you/.bruh/credentials.json");

    let provider = json!({"type": "shop", "name": "default"});
    let request = json!({"provider": provider, "key": " sk-1\n", "select": true});
    let saved = http(&server, "SaveProviderSetup", request).await.unwrap();
    assert_eq!(saved["saved"]["model"], "default");
    let request = json!({"provider": provider, "address": "http://a", "model": "m"});
    let saved = http(&server, "SaveProviderSetup", request).await.unwrap();
    assert_eq!(saved["saved"]["model"], "m");
    let id = ProviderId::default_instance("shop");
    {
        let saved = setup.0.lock().unwrap();
        assert!(saved.iter().all(|request| request.provider == id));
        let key = saved[0].key.as_ref().map(|key| key.as_str());
        assert_eq!((key, saved[0].select), (Some("sk-1"), true));
        assert!(saved[0].address.is_none() && saved[1].key.is_none());
        let address = saved[1].address.as_deref();
        assert_eq!((address, saved[1].select), (Some("http://a"), false));
    }
    for bad in [
        json!({"key": "sk-1"}),
        json!({"provider": provider, "key": "sk-1\nsk-2"}),
        json!({"provider": provider, "key": "k".repeat(9000)}),
    ] {
        let error = http(&server, "SaveProviderSetup", bad).await.unwrap_err();
        assert_eq!(error, "invalid_argument");
    }
    assert_eq!(setup.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn preparing_reports_progress_and_drops_an_install_with_its_stream_or_host() {
    let (dir, server, factory) = fixture();
    let setup = Arc::new(Setup::default());
    *factory.setup.lock().unwrap() = Some(setup.clone());
    let hosted = Hosted::start(&server, &dir.path().join("run/prepare.sock"));
    let prepare = |kind, install| pb::PrepareProviderSetupRequest {
        provider: crate::provider_identity::to_proto(&ProviderId::default_instance(kind)).into(),
        install,
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        let client = &hosted.client;
        for install in [false, true] {
            let mut stream = client
                .prepare_provider_setup(prepare("shop", install))
                .await
                .unwrap();
            assert!(
                !stream
                    .message()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_owned_message()
                    .progress
                    .is_empty()
            );
            let done = stream.message().await.unwrap().unwrap().to_owned_message();
            assert_eq!(done.requirements[0].met, install);
            assert!(stream.message().await.unwrap().is_none());
        }
        let mut failed = client
            .prepare_provider_setup(prepare("missing", false))
            .await
            .unwrap();
        assert!(failed.message().await.unwrap().is_some());
        assert_eq!(
            failed.message().await.err().unwrap().code,
            connectrpc::ErrorCode::FailedPrecondition
        );
        for shutdown in [false, true] {
            let mut stream = client
                .prepare_provider_setup(prepare("slow", true))
                .await
                .unwrap();
            assert!(stream.message().await.unwrap().is_some());
            setup.1.notified().await;
            if shutdown {
                server.shutdown.cancel();
                assert_eq!(
                    stream.message().await.err().unwrap().code,
                    connectrpc::ErrorCode::Canceled
                );
            } else {
                drop(stream);
            }
            setup.2.notified().await;
        }
    })
    .await
    .unwrap();
    hosted.finish(&server).await;
}

#[tokio::test]
async fn a_provider_that_is_not_ready_is_a_typed_refusal() {
    let (dir, server, factory) = fixture();
    let providers = http(&server, "ListProviders", json!({})).await.unwrap();
    assert_eq!(
        providers["defaultProvider"],
        json!({"type": "mock", "name": "default"})
    );
    factory.not_ready.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/native.sock"));
    let mock = ProviderId::default_instance("mock");
    let not_ready = pb::ProviderNotReady {
        provider: crate::provider_identity::to_proto(&mock).into(),
        reason: "mock: no key".into(),
        chosen: true,
        ..Default::default()
    };
    let name = "bruh.web.v1.ProviderNotReady";
    let expected = connectrpc::ErrorDetail::from_message(name, &not_ready);
    // A new conversation, one whose journal is named, a saved one and its copy.
    let saved = dir.path().join("saved.jsonl");
    let meta = bruh_core::session::Meta {
        provider: mock.clone(),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };
    drop(bruh_session_store::create_unlisted(&saved, &meta).unwrap());
    let path = |name: &str| Some(dir.path().join(name).display().to_string());
    for (path, journal) in [
        (None, None),
        (None, path("named.jsonl")),
        (path("saved.jsonl"), None),
        (path("saved.jsonl"), path("copy.jsonl")),
    ] {
        let error = hosted
            .client
            .create_conversation(pb::CreateConversationRequest {
                path,
                journal,
                ..Default::default()
            })
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, connectrpc::ErrorCode::FailedPrecondition);
        assert_eq!(error.message.as_deref(), Some("mock: no key"));
        let detail = &error.details[0];
        assert!(detail.type_url.ends_with(name), "{}", detail.type_url);
        assert_eq!(detail.value, expected.value);
    }
    // And the browser's.
    let (created, error) = http_answer(&server, "CreateConversation", json!({})).await;
    assert!(!created);
    assert_eq!(error["details"][0]["type"], name);
    assert_eq!(error["details"][0]["value"], json!(expected.value));
    assert!(!dir.path().join("copy.jsonl").exists());
    factory.not_ready.store(false, Ordering::SeqCst);
    hosted
        .client
        .create_conversation(pb::CreateConversationRequest {
            path: path("saved.jsonl"),
            journal: path("copy.jsonl"),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(dir.path().join("copy.jsonl").exists());
    for existing in [
        json!({"provider": ProviderId::default_instance("unready"), "model": "old"}),
        json!({"not": "a bruh settings file"}),
    ] {
        let settings = dir.path().join("local.settings.json");
        std::fs::write(&settings, existing.to_string()).unwrap();
        let error = hosted
            .client
            .create_conversation(pb::CreateConversationRequest {
                path: path("saved.jsonl"),
                journal: path("local.jsonl"),
                ..Default::default()
            })
            .await
            .err()
            .unwrap();
        assert!(error.message.unwrap().contains("already exists"));
        assert!(!dir.path().join("local.jsonl").exists());
        assert_eq!(
            std::fs::read_to_string(settings).unwrap(),
            existing.to_string()
        );
    }
    hosted.finish(&server).await;
}
