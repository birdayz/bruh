//! Secret approval, vault unlock/lock/sync, lease caching/revocation, and
//! Watch synchronization over `BruhService` (RFC 0029).

use super::*;
use bruh_secrets::{ListFilter, MemoryVault, SecretBroker, SecretTarget, VaultHub, VaultProvider};
use std::time::Duration;
use zeroize::Zeroizing;

struct SecretsFixture {
    broker: Arc<SecretBroker>,
    script: Value,
}

#[async_trait]
impl Factory for SecretsFixture {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        let tools = bruh_core::mock::tools();
        let agent = Agent::new(
            Arc::new(Mock::new(serde_json::from_value(self.script.clone())?)),
            tools,
            ToolCtx { cwd },
        )
        .with_system("base");
        Ok(SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: Some(self.broker.clone()),
            mcp: None,
            computers: None,
        })
    }

    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(Arc::new(bruh_core::provider::Instance::new(
            "default".to_string(),
            Arc::new(Mock::new(serde_json::from_value(self.script.clone())?)),
        )))
    }

    fn providers(&self) -> Vec<ProviderChoice> {
        vec![ProviderChoice {
            id: ProviderId::default_instance("mock"),
            available: true,
        }]
    }
}

fn secret_server(unlocked: bool) -> (tempfile::TempDir, Arc<Server>, Arc<SecretBroker>) {
    let vault = if unlocked {
        Arc::new(MemoryVault::new("bw"))
    } else {
        Arc::new(MemoryVault::locked("bw", "master-pw"))
    };
    vault.insert_login(
        "gh",
        "GitHub",
        ["https://github.com"],
        "alice@example.com",
        "gh-pass",
        Some("123456"),
    );
    let hub = Arc::new(VaultHub::new());
    hub.register(vault);
    let broker = Arc::new(SecretBroker::with_default_ttl(
        hub,
        Duration::from_secs(300),
    ));

    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(SecretsFixture {
        broker: broker.clone(),
        script: json!({"models":["mock-2"], "efforts":["high"], "window":128000, "steps":[]}),
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    (dir, Server::new(factory, store, options), broker)
}

#[tokio::test]
async fn snapshot_and_watch_deliver_approval_first_resolver_wins_and_lease_revocation() {
    let (_dir, server, broker) = secret_server(true);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;

    let vaults = snapshot["snapshot"]["secrets"]["vaults"]
        .as_array()
        .unwrap();
    assert_eq!(vaults.len(), 1);
    assert_eq!(vaults[0]["id"], "bw");
    assert_eq!(vaults[0]["state"], "VAULT_STATE_UNLOCKED");

    // Mint an opaque handle and request authorization from a tool task.
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let pw_handle = listed.items[0].fields["password"].clone();
    let broker_task = broker.clone();
    let auth_task = tokio::spawn(async move {
        broker_task
            .authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[pw_handle],
            )
            .await
    });

    // Watch emits Update::Secrets with the pending approval prompt.
    let seen = until(&mut tab, |v| {
        v["secrets"]["pendingRequests"]
            .as_array()
            .is_some_and(|r| !r.is_empty())
    })
    .await;
    let req = &seen.last().unwrap()["secrets"]["pendingRequests"][0];
    let req_id = req["id"].as_str().unwrap().to_string();
    assert_eq!(req["approval"]["agent"], "root");
    assert_eq!(
        req["approval"]["target"]["browser"]["origin"],
        "https://github.com"
    );
    assert_eq!(req["approval"]["items"][0]["itemName"], "GitHub");
    assert_eq!(req["approval"]["items"][0]["username"], "alice@example.com");
    assert_eq!(
        req["approval"]["items"][0]["originMatch"],
        "SECRET_ORIGIN_MATCH_MATCHES"
    );

    // Concurrent ResolveSecretRequest: first-writer-wins!
    let r1 = rpc(
        &server,
        "ResolveSecretRequest",
        json!({
            "conversationId": id,
            "requestId": req_id,
            "decision": "SECRET_DECISION_APPROVE_LEASE",
            "ttlSecs": "300",
        }),
    );
    let r2 = rpc(
        &server,
        "ResolveSecretRequest",
        json!({
            "conversationId": id,
            "requestId": req_id,
            "decision": "SECRET_DECISION_DENY",
            "denyReason": "too late",
        }),
    );
    let (res1, res2) = tokio::join!(r1, r2);
    assert!(res1.is_ok() ^ res2.is_ok(), "{res1:?} vs {res2:?}");
    let err = if let Err(err) = &res1 {
        err.as_str()
    } else {
        res2.as_ref().unwrap_err().as_str()
    };
    assert_eq!(err, "failed_precondition");

    // If ApproveLease won (or Deny won), verify corresponding outcome:
    if res1.is_ok() {
        let resolved = auth_task.await.unwrap().unwrap();
        assert_eq!(*resolved[0].value, "gh-pass");

        // Watch receives the active lease and clears pendingRequests.
        let seen_lease = until(&mut tab, |v| {
            v["secrets"]["activeLeases"]
                .as_array()
                .is_some_and(|l| !l.is_empty())
                && v["secrets"]["pendingRequests"].is_null()
        })
        .await;
        let lease_id = seen_lease.last().unwrap()["secrets"]["activeLeases"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // RevokeSecretLease removes the lease and publishes via Watch.
        ok(
            &server,
            "RevokeSecretLease",
            json!({ "conversationId": id, "leaseId": lease_id }),
        )
        .await;
        until(&mut tab, |v| {
            v.get("secrets").is_some() && v["secrets"]["activeLeases"].is_null()
        })
        .await;
    } else {
        assert!(auth_task.await.unwrap().is_err());
        until(&mut tab, |v| {
            v.get("secrets").is_some() && v["secrets"]["pendingRequests"].is_null()
        })
        .await;
    }

    // Unknown decision is invalid_argument.
    assert_eq!(
        rpc(
            &server,
            "ResolveSecretRequest",
            json!({
                "conversationId": id,
                "requestId": "missing",
                "decision": "SECRET_DECISION_UNSPECIFIED",
            }),
        )
        .await
        .unwrap_err(),
        "invalid_argument"
    );

    server.close().await;
}

#[tokio::test]
async fn unlock_lock_sync_and_revoke_all_via_rpc_and_watch() {
    let (_dir, server, broker) = secret_server(false);
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    assert_eq!(
        snapshot["snapshot"]["secrets"]["vaults"][0]["state"],
        "VAULT_STATE_LOCKED"
    );
    assert_eq!(
        snapshot["snapshot"]["secrets"]["vaults"][0]["canUnlockInteractive"],
        true
    );

    // Trigger an unlock request from an agent.
    let broker_task = broker.clone();
    let unlock_waiter =
        tokio::spawn(async move { broker_task.request_unlock("root", "bw", "need creds").await });
    until(&mut tab, |v| {
        v["secrets"]["pendingRequests"]
            .as_array()
            .is_some_and(|r| r.len() == 1 && r[0]["unlock"]["vault"] == "bw")
    })
    .await;

    // Wrong password returns failed_precondition and leaves request pending.
    assert_eq!(
        rpc(
            &server,
            "UnlockVault",
            json!({ "conversationId": id, "vault": "bw", "password": "wrong" }),
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );
    assert_eq!(broker.pending_requests().len(), 1);

    // Empty password on a password-protected vault also fails cleanly.
    assert_eq!(
        rpc(
            &server,
            "UnlockVault",
            json!({ "conversationId": id, "vault": "bw", "password": "" }),
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );

    // Correct password unlocks vault, resolves waiter, and updates Watch.
    ok(
        &server,
        "UnlockVault",
        json!({ "conversationId": id, "vault": "bw", "password": "master-pw" }),
    )
    .await;
    unlock_waiter.await.unwrap().unwrap();
    until(&mut tab, |v| {
        v["secrets"]["vaults"][0]["state"] == "VAULT_STATE_UNLOCKED"
            && v["secrets"]["pendingRequests"].is_null()
    })
    .await;

    // SyncVault succeeds while unlocked.
    ok(
        &server,
        "SyncVault",
        json!({ "conversationId": id, "vault": "bw" }),
    )
    .await;

    // Create a lease via approve-lease flow, then verify LockVault clears it.
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let pw_handle = listed.items[0].fields["password"].clone();
    let broker_task2 = broker.clone();
    let auth_task = tokio::spawn(async move {
        broker_task2
            .authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "curl".into(),
                },
                &[pw_handle],
            )
            .await
    });
    let seen = until(&mut tab, |v| {
        v["secrets"]["pendingRequests"]
            .as_array()
            .is_some_and(|r| !r.is_empty())
    })
    .await;
    let req_id = seen.last().unwrap()["secrets"]["pendingRequests"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    ok(
        &server,
        "ResolveSecretRequest",
        json!({
            "conversationId": id,
            "requestId": req_id,
            "decision": "SECRET_DECISION_APPROVE_LEASE",
        }),
    )
    .await;
    let _ = auth_task.await.unwrap().unwrap();
    until(&mut tab, |v| {
        v["secrets"]["activeLeases"]
            .as_array()
            .is_some_and(|l| l.len() == 1)
    })
    .await;

    // Empty lease_id revokes all leases.
    ok(
        &server,
        "RevokeSecretLease",
        json!({ "conversationId": id, "leaseId": "" }),
    )
    .await;
    until(&mut tab, |v| {
        v.get("secrets").is_some() && v["secrets"]["activeLeases"].is_null()
    })
    .await;

    // LockVault locks the vault and notifies Watch.
    ok(
        &server,
        "LockVault",
        json!({ "conversationId": id, "vault": "bw" }),
    )
    .await;
    until(&mut tab, |v| {
        v["secrets"]["vaults"][0]["state"] == "VAULT_STATE_LOCKED"
    })
    .await;

    // SyncVault fails when locked.
    assert_eq!(
        rpc(
            &server,
            "SyncVault",
            json!({ "conversationId": id, "vault": "bw" }),
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );

    // Pinentry / passwordless vault accepts empty password -> None.
    let no_pw_vault = Arc::new(MemoryVault::new("rbw"));
    no_pw_vault.lock().await.unwrap();
    broker.hub().register(no_pw_vault);
    ok(
        &server,
        "UnlockVault",
        json!({ "conversationId": id, "vault": "rbw", "password": "" }),
    )
    .await;

    drop(tab);
    server.close().await;

    // After server.close(), broker has no active leases left.
    assert!(broker.state().await.active_leases.is_empty());
    let _ = Zeroizing::new(String::new());
}

#[tokio::test]
async fn secret_rpcs_fail_cleanly_when_broker_is_absent() {
    let (_dir, server, _) = fixture(json!([]));
    let id = create(&server).await;

    for (method, payload) in [
        (
            "ResolveSecretRequest",
            json!({
                "conversationId": id,
                "requestId": "r1",
                "decision": "SECRET_DECISION_DENY",
            }),
        ),
        (
            "UnlockVault",
            json!({ "conversationId": id, "vault": "bw", "password": "pw" }),
        ),
        ("LockVault", json!({ "conversationId": id, "vault": "bw" })),
        ("SyncVault", json!({ "conversationId": id, "vault": "bw" })),
        (
            "RevokeSecretLease",
            json!({ "conversationId": id, "leaseId": "" }),
        ),
    ] {
        assert_eq!(
            rpc(&server, method, payload).await.unwrap_err(),
            "failed_precondition",
            "{method} should fail with failed_precondition"
        );
    }

    server.close().await;
}

#[tokio::test]
async fn resolve_secret_request_rejects_out_of_range_lease_ttl() {
    let (_dir, server, broker) = secret_server(true);
    let id = create(&server).await;
    let listed = broker.list(None, &ListFilter::default()).await.unwrap();
    let pw_handle = listed.items[0].fields["password"].clone();
    let broker_task = broker.clone();
    let auth_task = tokio::spawn(async move {
        broker_task
            .authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[pw_handle],
            )
            .await
    });

    let req_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state = broker.state().await;
            if let Some(req) = state.pending_requests.first() {
                break req.id.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    for bad_ttl in [0u64, 86_401, 1u64 << 63, u64::MAX] {
        assert_eq!(
            rpc(
                &server,
                "ResolveSecretRequest",
                json!({
                    "conversationId": id,
                    "requestId": req_id,
                    "decision": "SECRET_DECISION_APPROVE_LEASE",
                    "ttlSecs": bad_ttl.to_string(),
                }),
            )
            .await
            .unwrap_err(),
            "invalid_argument",
            "ttl_secs={bad_ttl} should be rejected"
        );
    }

    ok(
        &server,
        "ResolveSecretRequest",
        json!({
            "conversationId": id,
            "requestId": req_id,
            "decision": "SECRET_DECISION_APPROVE_LEASE",
            "ttlSecs": "86400",
        }),
    )
    .await;
    let resolved = auth_task.await.unwrap().unwrap();
    assert_eq!(resolved.len(), 1);
    server.close().await;
}
