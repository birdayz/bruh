use super::*;
use bruh_config::{BitwardenVaultSettings, ExposeUsernamesMode, VaultSettings};
use bruh_secrets::{ApprovalDecision, MemoryVault, SecretRequestKind};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn cli_factory_shares_vault_hub_isolates_brokers_and_guards_tools() {
    let dir = tempfile::tempdir().unwrap();

    let mut config = Config::default();
    config.secrets.vaults.insert(
        "bitwarden".into(),
        VaultSettings::Bitwarden(BitwardenVaultSettings {
            server: "https://vault.example.org".into(),
            email: "alice@example.org".into(),
            expose_usernames: ExposeUsernamesMode::False,
            enabled: true,
        }),
    );

    let hub = ConfigHub::start(MemoryLoader::new(config.clone()))
        .await
        .unwrap();
    let script_source = r#"
        import { readFileSync } from 'node:fs';
        const listed = await tools.call('secrets.list', {});
        try {
            readFileSync(listed.items[0].fields.password, 'utf8');
            return 'unexpected-success';
        } catch (err: any) {
            return String(err?.code ?? err);
        }
    "#;
    let provider = Arc::new(bruh_core::mock::Mock::new(
        serde_json::from_value(json!({
            "steps": [
                {"calls": [{"id": "s1", "name": "script", "args": json!({"source": script_source}).to_string()}]},
                {"text": "checked"}
            ]
        }))
        .unwrap(),
    ));
    let mut providers = bruh_core::provider::Providers::new();
    providers.register(provider.clone());

    let mut opts = web_browser_opts(crate::Command::Web);
    opts.no_browser = true;
    opts.no_desktop = true;

    let vault_hub = crate::secrets::build_vault_hub(&config.secrets, false);
    assert_eq!(vault_hub.ids(), vec!["bitwarden"]);
    // Replace the network-backed BitwardenVault with a locked MemoryVault for in-process wiring checks.
    let mem = Arc::new(MemoryVault::locked("bitwarden", "master-pw"));
    mem.insert_login(
        "gh-1",
        "GitHub",
        ["https://github.com/login"],
        "alice@example.com",
        "top_secret_pw_999",
        None,
    );
    vault_hub.register(mem);

    let factory = CliFactory {
        provider: provider.clone(),
        providers: providers.clone(),
        provider_config: hub.handle().current().value.clone(),
        session_plugins: Default::default(),
        provider_login: None,
        config: hub.handle(),
        vault_hub,
        vault_settings: Arc::new(std::sync::Mutex::new(config.secrets.clone())),
        opts: opts.clone(),
        host_mcp: None,
        desktop: Arc::default(),
        embedded: None,
    };

    let mut built1 = factory
        .build_scoped(dir.path().to_path_buf(), None, false)
        .await
        .unwrap();
    let built2 = factory
        .build_scoped(dir.path().to_path_buf(), None, false)
        .await
        .unwrap();

    let broker1 = built1.secrets.clone().expect("conv1 secrets");
    let broker2 = built2.secrets.clone().expect("conv2 secrets");
    assert!(Arc::ptr_eq(broker1.hub(), broker2.hub()));

    // Initially locked.
    let initial = broker1.list(None, &Default::default()).await.unwrap();
    assert!(initial.locked);
    assert!(initial.items.is_empty());

    // Unlocking via conv1 unlocks the shared VaultHub for conv2 too.
    broker1
        .unlock_vault(
            "bitwarden",
            Some(zeroize::Zeroizing::new("master-pw".into())),
        )
        .await
        .unwrap();

    let listed1 = broker1.list(None, &Default::default()).await.unwrap();
    let listed2 = broker2.list(None, &Default::default()).await.unwrap();
    assert!(!listed1.locked);
    assert!(!listed2.locked);
    assert_eq!(listed1.items.len(), 1);
    assert_eq!(listed2.items.len(), 1);
    let handle1 = listed1.items[0].fields["password"].clone();
    let handle2 = listed2.items[0].fields["password"].clone();
    assert_ne!(handle1, handle2);
    assert!(broker1.contains_active_handle_str(&handle1));
    assert!(!broker2.contains_active_handle_str(&handle1));

    // SecretTools & ElicitationTools are registered as nested tools for root and child agents.
    let root_tools = &built1.tools;
    assert!(root_tools.get("secrets.list").is_some());
    assert!(root_tools.get("secrets.unlock").is_some());
    assert!(root_tools.get("secrets.revoke").is_some());
    assert!(root_tools.get("elicitation.call").is_some());
    assert!(root_tools.get("elicitation.respond").is_some());

    // NodeHost secret guard rejects conv1's handle inside script's node:fs.
    let (tx, _rx) = bruh_core::event::channel();
    built1
        .session
        .agent
        .run("verify script guard", &tx)
        .await
        .unwrap();
    let script_out = built1
        .session
        .agent
        .items()
        .iter()
        .find_map(|item| match item {
            bruh_core::Item::ToolResult { id, output, .. } if id == "s1" => Some(output.as_str()),
            _ => None,
        })
        .expect("script tool result");
    assert!(
        script_out.contains("ERR_ACCESS_DENIED") || script_out.contains("secret handle"),
        "{script_out}"
    );

    // Bash tool is wrapped in SecretToolWrapper: requires approval and blocks secret echo in output.
    let bash_tool = root_tools.get("bash").unwrap();
    let ctx = ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    let mut rx = broker1.subscribe();
    let run_fut = bash_tool.run(
        json!({ "command": format!("printf '%s' '{handle1}'") }),
        &ctx,
    );
    let approve_fut = async {
        let req_id = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(req) = broker1.pending_requests().first() {
                    assert!(matches!(req.request, SecretRequestKind::Approval(_)));
                    break req.id.clone();
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        broker1
            .resolve_request(&req_id, ApprovalDecision::ApproveOnce)
            .unwrap();
    };
    let (out, ()) = tokio::join!(run_fut, approve_fut);
    let done = match out {
        bruh_core::tool::ToolOut::Done(d) => d,
        bruh_core::tool::ToolOut::Deferred(f) => f.await,
    };
    assert!(done.is_error, "expected output leak block: {}", done.text);
    assert!(done.text.contains("blocked"), "{}", done.text);
    assert!(!done.text.contains("top_secret_pw_999"), "{}", done.text);

    // --no-secrets disables secrets completely.
    opts.no_secrets = true;
    let disabled_hub = crate::secrets::build_vault_hub(&config.secrets, true);
    assert!(disabled_hub.is_empty());
    let disabled_factory = CliFactory {
        provider,
        providers,
        provider_config: hub.handle().current().value.clone(),
        session_plugins: Default::default(),
        provider_login: None,
        config: hub.handle(),
        vault_hub: disabled_hub,
        vault_settings: Arc::new(std::sync::Mutex::new(config.secrets)),
        opts,
        host_mcp: None,
        desktop: Arc::default(),
        embedded: None,
    };
    let built3 = disabled_factory
        .build_scoped(dir.path().to_path_buf(), None, false)
        .await
        .unwrap();
    assert!(built3.secrets.is_none());
    assert!(built3.tools.get("secrets.list").is_none());
    assert!(built3.tools.get("elicitation.call").is_none());

    for mut built in [built1, built2, built3] {
        built
            .session
            .agent
            .tasks()
            .shutdown(bruh_core::process::GRACE)
            .await;
        if let Some(agents) = built.agents.take() {
            agents.shutdown(bruh_core::process::GRACE).await;
        }
        if let Some(res) = built.session.resources.take() {
            res.close().await;
        }
    }
    hub.close().await;
}
