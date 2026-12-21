//! Password manager wiring, startup `BW_SESSION` stripping, TUI control, and
//! non-interactive fail-closed handling (RFC 0029).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use bruh_config::{
    DEFAULT_SECRETS_TTL_SECS, ExposeUsernamesMode, MAX_SECRETS_TTL_SECS, SecretsSettings,
    VaultSettings,
};
use bruh_secrets::{
    ApprovalDecision, BitwardenConfig, BitwardenVault, DEFAULT_LEASE_TTL_SECS, ExposeUsernames,
    MAX_LEASE_TTL_SECS, SecretBroker, SecretState, SecretToolWrapper, VaultHub, VaultProvider,
};

const _: () = assert!(DEFAULT_SECRETS_TTL_SECS == DEFAULT_LEASE_TTL_SECS);
const _: () = assert!(MAX_SECRETS_TTL_SECS == MAX_LEASE_TTL_SECS);
use futures_util::future::BoxFuture;
use tokio::sync::watch;
use zeroize::Zeroizing;

static STARTUP_WEB_TOKEN: std::sync::OnceLock<std::result::Result<String, std::env::VarError>> =
    std::sync::OnceLock::new();
static STARTUP_CLASSIFIER_KEY: std::sync::OnceLock<
    std::result::Result<String, std::env::VarError>,
> = std::sync::OnceLock::new();

/// Remove inherited credentials (`BW_SESSION`, `BRUH_WEB_TOKEN`,
/// `BRUH_CLASSIFIER_MODEL_API_KEY`) from the process environment at the very
/// start of `main()` before the Tokio runtime spawns worker threads, capturing
/// what `daemon` and `classifier` need in process memory so child processes
/// (`bash`, `script`, `mcp`) never inherit ambient secrets.
///
/// # Safety
///
/// Must run while the process is still single-threaded.
pub(crate) unsafe fn strip_startup_env() {
    let _ = STARTUP_WEB_TOKEN.set(std::env::var("BRUH_WEB_TOKEN"));
    let _ = STARTUP_CLASSIFIER_KEY.set(std::env::var("BRUH_CLASSIFIER_MODEL_API_KEY"));
    // SAFETY: No other threads can access the environment during mutation.
    unsafe {
        std::env::remove_var("BW_SESSION");
        std::env::remove_var("BRUH_WEB_TOKEN");
        std::env::remove_var("BRUH_CLASSIFIER_MODEL_API_KEY");
    }
}

pub(crate) fn web_token() -> std::result::Result<String, std::env::VarError> {
    STARTUP_WEB_TOKEN
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::var("BRUH_WEB_TOKEN"))
}

pub(crate) fn classifier_api_key() -> std::result::Result<String, std::env::VarError> {
    STARTUP_CLASSIFIER_KEY
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::var("BRUH_CLASSIFIER_MODEL_API_KEY"))
}

pub fn map_expose_usernames(mode: ExposeUsernamesMode) -> ExposeUsernames {
    match mode {
        ExposeUsernamesMode::False => ExposeUsernames::False,
        ExposeUsernamesMode::Masked => ExposeUsernames::Masked,
        ExposeUsernamesMode::True => ExposeUsernames::True,
    }
}

fn build_provider(id: &str, settings: &VaultSettings) -> Arc<dyn VaultProvider> {
    match settings {
        VaultSettings::Bitwarden(cfg) => Arc::new(BitwardenVault::new(
            id,
            BitwardenConfig {
                server: cfg.server.clone(),
                email: cfg.email.clone(),
                expose_usernames: map_expose_usernames(cfg.expose_usernames),
                device_id_path: None,
            },
        )),
    }
}

pub fn build_vault_hub(settings: &SecretsSettings, no_secrets: bool) -> Arc<VaultHub> {
    let hub = Arc::new(VaultHub::new());
    if no_secrets || !settings.enabled || settings.vaults.is_empty() {
        return hub;
    }
    for (id, vault) in &settings.vaults {
        let VaultSettings::Bitwarden(cfg) = vault;
        if !cfg.enabled {
            continue;
        }
        hub.register(build_provider(id, vault));
    }
    hub
}

/// Reconcile an existing `VaultHub` against a new `SecretsSettings` while
/// preserving live (potentially unlocked) `VaultProvider` instances for
/// unchanged vault entries.
pub fn reconcile_vault_hub(
    hub: &VaultHub,
    previous: &SecretsSettings,
    next: &SecretsSettings,
    no_secrets: bool,
) {
    if no_secrets || !next.enabled || next.vaults.is_empty() {
        hub.replace_all(BTreeMap::new());
        return;
    }
    let mut providers: BTreeMap<String, Arc<dyn VaultProvider>> = BTreeMap::new();
    for (id, vault) in &next.vaults {
        let VaultSettings::Bitwarden(cfg) = vault;
        if !cfg.enabled {
            continue;
        }
        if previous.enabled
            && !previous.vaults.is_empty()
            && previous.vaults.get(id) == Some(vault)
            && let Some(existing) = hub.get(id)
        {
            providers.insert(id.clone(), existing);
        } else {
            providers.insert(id.clone(), build_provider(id, vault));
        }
    }
    hub.replace_all(providers);
}

/// Build the built-in tool registry (`read`, `write`, `edit`, `bash`), wrapping
/// `bash` in [`SecretToolWrapper`] when secrets are active.
pub(crate) fn builtin_registry(
    bash: bruh_core::tools::Bash,
    secrets: Option<&Arc<SecretBroker>>,
) -> bruh_core::Registry {
    let r = bruh_core::Registry::new();
    let read = Arc::new(bruh_core::tools::Read);
    r.register(read.clone(), read.definition())
        .expect("built-in tool names collide");
    let write = Arc::new(bruh_core::tools::Write::default());
    r.register(write.clone(), write.definition())
        .expect("built-in tool names collide");
    let edit = Arc::new(bruh_core::tools::Edit::default());
    r.register(edit.clone(), edit.definition())
        .expect("built-in tool names collide");
    let bash_def = bash.definition();
    let bash_tool: Arc<dyn bruh_core::Tool> = match secrets {
        Some(broker) => Arc::new(SecretToolWrapper::new(
            "bash",
            Arc::new(bash),
            Arc::clone(broker),
            bruh_agents::ROOT,
        )),
        None => Arc::new(bash),
    };
    r.register(bash_tool, bash_def)
        .expect("built-in tool names collide");
    r
}

/// Register the `phone` tool when this machine has `adb`, wrapped so a secret
/// handle can be typed into a field without the model ever holding the value.
pub(crate) fn register_phone(
    toolbox: &bruh_core::Registry,
    secrets: Option<&Arc<SecretBroker>>,
) -> anyhow::Result<()> {
    let Some(phone) = bruh_phone::Phone::detect() else {
        return Ok(());
    };
    let def = phone.definition();
    let tool: Arc<dyn bruh_core::Tool> = match secrets {
        Some(broker) => Arc::new(SecretToolWrapper::new(
            "phone",
            Arc::new(phone),
            Arc::clone(broker),
            bruh_agents::ROOT,
        )),
        None => Arc::new(phone),
    };
    toolbox.register(tool, def)?;
    Ok(())
}

/// Watch a `secrets` configuration section and reconcile the shared `VaultHub`
/// while revoking active conversation leases whenever `SecretsSettings` changes.
pub fn spawn_config_reconciler(
    hub: Arc<VaultHub>,
    applied_settings: Arc<Mutex<SecretsSettings>>,
    broker: Option<Arc<SecretBroker>>,
    section: bruh_config::runtime::Section<SecretsSettings>,
    no_secrets: bool,
) -> tokio::task::JoinHandle<()> {
    let mut updates = section.subscribe();
    tokio::spawn(async move {
        while updates.changed().await.is_ok() {
            let next = updates.borrow_and_update().value.clone();
            let changed = {
                let mut guard = applied_settings.lock().unwrap();
                let changed = *guard != *next;
                if changed {
                    reconcile_vault_hub(&hub, &guard, &next, no_secrets);
                    *guard = (*next).clone();
                }
                changed
            };
            if changed && let Some(broker) = &broker {
                broker.revoke_by_ref(None);
            }
        }
    })
}

/// Non-blocking [`bruh_tui::SecretControl`] backed by a local [`SecretBroker`].
pub struct LocalSecretControl {
    broker: Arc<SecretBroker>,
    cached: Arc<Mutex<SecretState>>,
    tx: watch::Sender<u64>,
    watcher: tokio::task::JoinHandle<()>,
}

impl Drop for LocalSecretControl {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl LocalSecretControl {
    pub async fn new(broker: Arc<SecretBroker>) -> Arc<Self> {
        let mut sub = broker.subscribe();
        let initial = broker.state().await;
        let cached = Arc::new(Mutex::new(initial));
        let (tx, _) = watch::channel(0u64);

        let bg_broker = broker.clone();
        let bg_cached = cached.clone();
        let bg_tx = tx.clone();
        let watcher = tokio::spawn(async move {
            loop {
                let has_leases = !bg_cached.lock().unwrap().active_leases.is_empty();
                if has_leases {
                    tokio::select! {
                        changed = sub.changed() => {
                            if changed.is_err() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                } else if sub.changed().await.is_err() {
                    break;
                }
                let next = bg_broker.state().await;
                *bg_cached.lock().unwrap() = next;
                bg_tx.send_modify(|v| *v += 1);
            }
        });

        Arc::new(Self {
            broker,
            cached,
            tx,
            watcher,
        })
    }
}

impl bruh_tui::SecretControl for LocalSecretControl {
    fn state(&self) -> SecretState {
        self.cached.lock().unwrap().clone()
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    fn resolve(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> BoxFuture<'static, Result<()>> {
        let broker = self.broker.clone();
        let cached = self.cached.clone();
        let tx = self.tx.clone();
        let request_id = request_id.to_string();
        Box::pin(async move {
            let res = broker.resolve_request(&request_id, decision);
            *cached.lock().unwrap() = broker.state().await;
            tx.send_modify(|v| *v += 1);
            res
        })
    }

    fn unlock(
        &self,
        vault: &str,
        password: Option<Zeroizing<String>>,
    ) -> BoxFuture<'static, Result<()>> {
        let broker = self.broker.clone();
        let cached = self.cached.clone();
        let tx = self.tx.clone();
        let vault = vault.to_string();
        Box::pin(async move {
            let res = broker.unlock_vault(&vault, password).await;
            *cached.lock().unwrap() = broker.state().await;
            tx.send_modify(|v| *v += 1);
            res
        })
    }

    fn lock(&self, vault: &str) -> BoxFuture<'static, Result<()>> {
        let broker = self.broker.clone();
        let cached = self.cached.clone();
        let tx = self.tx.clone();
        let vault = vault.to_string();
        Box::pin(async move {
            let res = broker.lock_vault(&vault).await;
            *cached.lock().unwrap() = broker.state().await;
            tx.send_modify(|v| *v += 1);
            res
        })
    }

    fn sync(&self, vault: &str) -> BoxFuture<'static, Result<()>> {
        let broker = self.broker.clone();
        let cached = self.cached.clone();
        let tx = self.tx.clone();
        let vault = vault.to_string();
        Box::pin(async move {
            let res = broker.sync_vault(&vault).await;
            *cached.lock().unwrap() = broker.state().await;
            tx.send_modify(|v| *v += 1);
            res
        })
    }

    fn revoke(&self, lease_id: Option<&str>) -> BoxFuture<'static, Result<()>> {
        let broker = self.broker.clone();
        let cached = self.cached.clone();
        let tx = self.tx.clone();
        let lease_id = lease_id.map(str::to_string);
        Box::pin(async move {
            broker.revoke_by_ref(lease_id.as_deref());
            *cached.lock().unwrap() = broker.state().await;
            tx.send_modify(|v| *v += 1);
            Ok(())
        })
    }
}

/// Immediately deny any secret approval or unlock request in non-interactive
/// modes so `secrets.list` stays available while secret injection/unlock fails
/// closed instead of hanging.
pub fn spawn_non_interactive_denier(
    broker: Arc<SecretBroker>,
    reason: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = broker.subscribe();
        loop {
            rx.borrow_and_update();
            for req in broker.pending_requests() {
                let _ = broker.resolve_request(
                    &req.id,
                    ApprovalDecision::Deny {
                        reason: Some(reason.to_string()),
                    },
                );
            }
            if rx.changed().await.is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_config::BitwardenVaultSettings;
    use bruh_secrets::{ListFilter, MemoryVault, SecretTarget, VaultStatus};
    use bruh_tui::SecretControl as _;

    #[test]
    fn build_vault_hub_respects_no_secrets_and_enabled_flags() {
        let empty = SecretsSettings::default();
        assert!(build_vault_hub(&empty, false).is_empty());

        let mut settings = SecretsSettings::default();
        settings.vaults.insert(
            "main".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "alice@example.org".into(),
                expose_usernames: ExposeUsernamesMode::Masked,
                enabled: true,
            }),
        );
        settings.vaults.insert(
            "off".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "off@example.org".into(),
                enabled: false,
                ..Default::default()
            }),
        );
        settings.vaults.insert(
            "work".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vaultwarden.example.net".into(),
                email: "bob@example.org".into(),
                expose_usernames: ExposeUsernamesMode::True,
                enabled: true,
            }),
        );

        let disabled_by_flag = build_vault_hub(&settings, true);
        assert!(disabled_by_flag.is_empty());

        let mut disabled_cfg = settings.clone();
        disabled_cfg.enabled = false;
        assert!(build_vault_hub(&disabled_cfg, false).is_empty());

        let hub = build_vault_hub(&settings, false);
        assert_eq!(hub.ids(), vec!["main", "work"]);
    }

    #[tokio::test]
    async fn reconcile_vault_hub_preserves_unchanged_providers_across_reloads() {
        let mut initial = SecretsSettings::default();
        initial.vaults.insert(
            "keep".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "keep@example.org".into(),
                expose_usernames: ExposeUsernamesMode::False,
                enabled: true,
            }),
        );
        initial.vaults.insert(
            "modify".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "modify@example.org".into(),
                expose_usernames: ExposeUsernamesMode::False,
                enabled: true,
            }),
        );
        initial.vaults.insert(
            "remove".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "remove@example.org".into(),
                expose_usernames: ExposeUsernamesMode::False,
                enabled: true,
            }),
        );

        let hub = build_vault_hub(&initial, false);
        let orig_keep = hub.get("keep").unwrap();
        let orig_modify = hub.get("modify").unwrap();

        let mut next = initial.clone();
        next.default_ttl_secs = 120;
        next.vaults.remove("remove");
        next.vaults.insert(
            "modify".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://vault.example.org".into(),
                email: "modify@example.org".into(),
                expose_usernames: ExposeUsernamesMode::True,
                enabled: true,
            }),
        );
        next.vaults.insert(
            "added".into(),
            VaultSettings::Bitwarden(BitwardenVaultSettings {
                server: "https://bitwarden.example.net".into(),
                email: "added@example.org".into(),
                expose_usernames: ExposeUsernamesMode::Masked,
                enabled: true,
            }),
        );

        reconcile_vault_hub(&hub, &initial, &next, false);
        assert_eq!(hub.ids(), vec!["added", "keep", "modify"]);
        assert!(Arc::ptr_eq(&orig_keep, &hub.get("keep").unwrap()));
        assert!(!Arc::ptr_eq(&orig_modify, &hub.get("modify").unwrap()));

        // Disabling secrets clears all providers.
        let mut off = next.clone();
        off.enabled = false;
        reconcile_vault_hub(&hub, &next, &off, false);
        assert!(hub.is_empty());
    }

    #[tokio::test]
    async fn local_secret_control_tracks_state_delegates_actions_and_stops_on_drop() {
        let vault = Arc::new(MemoryVault::locked("bw", "master"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "secret-pw",
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::with_default_ttl(
            hub,
            Duration::from_secs(600),
        ));

        let control = LocalSecretControl::new(broker.clone()).await;
        assert_eq!(control.state().default_ttl_secs, Some(600));
        assert_eq!(control.state().vaults.len(), 1);
        assert!(matches!(
            control.state().vaults[0].status,
            VaultStatus::Locked { .. }
        ));

        let mut sub = control.subscribe();
        control
            .unlock("bw", Some(Zeroizing::new("master".into())))
            .await
            .unwrap();
        assert_eq!(control.state().vaults[0].status, VaultStatus::Unlocked);
        assert!(sub.has_changed().unwrap());
        sub.borrow_and_update();

        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw = listed.items[0].fields["password"].clone();
        let b2 = broker.clone();
        let task = tokio::spawn(async move {
            b2.authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "curl".into(),
                },
                &[pw],
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while control.state().pending_requests.is_empty() {
                sub.changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        let req_id = control.state().pending_requests[0].id.clone();
        control
            .resolve(
                &req_id,
                ApprovalDecision::ApproveLease { ttl_secs: Some(60) },
            )
            .await
            .unwrap();
        let resolved = task.await.unwrap().unwrap();
        assert_eq!(*resolved[0].value, "secret-pw");
        assert_eq!(control.state().active_leases.len(), 1);

        let lease_id = control.state().active_leases[0].id.clone();
        control.revoke(Some(&lease_id)).await.unwrap();
        assert!(control.state().active_leases.is_empty());

        control.sync("bw").await.unwrap();
        control.lock("bw").await.unwrap();
        assert!(matches!(
            control.state().vaults[0].status,
            VaultStatus::Locked { .. }
        ));

        // Dropping the last Arc aborts the background watcher task cleanly.
        let weak = Arc::downgrade(&control);
        drop(control);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn non_interactive_denier_allows_list_and_fails_closed_on_use_and_unlock() {
        let vault = Arc::new(MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "secret-pw",
            None,
        );
        let locked_vault = Arc::new(MemoryVault::locked("locked", "pw"));
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        hub.register(locked_vault);
        let broker = Arc::new(SecretBroker::new(hub));

        let denier = spawn_non_interactive_denier(
            broker.clone(),
            "cannot request secret approval in non-interactive mode",
        );

        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        assert_eq!(listed.items.len(), 1);
        let pw = listed.items[0].fields["password"].clone();

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            broker.authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "echo".into(),
                },
                &[pw],
            ),
        )
        .await
        .expect("denier did not resolve approval immediately")
        .unwrap_err();
        assert!(err.to_string().contains("non-interactive mode"), "{err}");

        let unlock_err = tokio::time::timeout(
            Duration::from_secs(2),
            broker.request_unlock("root", "locked", "need creds"),
        )
        .await
        .expect("denier did not resolve unlock immediately")
        .unwrap_err();
        assert!(
            unlock_err.to_string().contains("non-interactive mode"),
            "{unlock_err}"
        );

        denier.abort();
    }
}
