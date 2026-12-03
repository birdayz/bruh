pub mod bitwarden;
pub mod guard;
pub mod tools;
pub mod vault;
pub mod wrapper;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use bruh_core::tool::{Done, Exposure, Registry, Rejected, ToolSet};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;
use zeroize::Zeroizing;

pub use bitwarden::{BitwardenConfig, BitwardenVault};
pub use guard::{
    DeterministicLeakGuard, GuardContext, GuardVerdict, SecretOutputGuard, scrub_or_block,
    scrub_or_block_for_tool,
};
pub use tools::SecretTools;
pub use vault::{
    ApprovalItemView, ExposeUsernames, FieldDescriptor, FieldKind, ItemKind, ListFilter,
    MemoryItem, MemoryVault, OriginMatch, SecondFactorChallenge, SecondFactorProvider,
    VaultItemSummary, VaultProvider, VaultStatus, check_origin_match, custom_field_key,
    mask_username, matches_filter, sanitize_host_uri, sanitize_hosts,
};
pub use wrapper::SecretToolWrapper;

pub const HANDLE_PREFIX: &str = "bruh_secret_";
pub const DEFAULT_LEASE_TTL_SECS: u64 = 300;
pub const MAX_LEASE_TTL_SECS: u64 = 86_400;
/// How long an approval or unlock prompt waits for the human before it is
/// withdrawn and the waiting call fails with an actionable error. Without a
/// bound, a prompt nobody sees blocks the call until the caller's own deadline
/// (e.g. a script wall-time limit) cancels it, which also withdraws the prompt,
/// so the agent never learns that a human decision was needed.
pub const DEFAULT_PROMPT_TIMEOUT_SECS: u64 = 180;
/// `list` re-syncs an unlocked vault whose last sync is older than this, so
/// entries edited in the password manager reach the agent without a relock.
pub const AUTO_SYNC_AFTER: Duration = Duration::from_secs(30);

/// Strip `BW_SESSION` from child process environments (`bash`, `mcp` stdio, etc.)
/// so subprocesses cannot steal Bitwarden session tokens from the host environment.
pub fn strip_vault_env(cmd: &mut tokio::process::Command) {
    cmd.env_remove("BW_SESSION");
}

#[derive(Clone)]
pub struct ResolvedField {
    pub handle: String,
    pub vault: String,
    pub item_id: String,
    pub item_name: String,
    pub field_key: String,
    pub kind: FieldKind,
    pub sensitive: bool,
    pub value: Zeroizing<String>,
}

impl fmt::Debug for ResolvedField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedField")
            .field("handle", &self.handle)
            .field("vault", &self.vault)
            .field("item_id", &self.item_id)
            .field("item_name", &self.item_name)
            .field("field_key", &self.field_key)
            .field("kind", &self.kind)
            .field("sensitive", &self.sensitive)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretTarget {
    Browser { origin: String, tls_verified: bool },
    Tool { name: String, summary: String },
    Elicitation { server: String, message: String },
}

impl SecretTarget {
    fn scope_key(&self) -> String {
        match self {
            SecretTarget::Browser { origin, .. } => format!("browser:{origin}"),
            SecretTarget::Tool { name, .. } => format!("tool:{name}"),
            SecretTarget::Elicitation { server, .. } => format!("elicitation:{server}"),
        }
    }

    fn label(&self) -> String {
        match self {
            SecretTarget::Browser { origin, .. } => format!("Browser · {origin}"),
            SecretTarget::Tool { name, .. } => format!("Tool · {name}"),
            SecretTarget::Elicitation { server, .. } => format!("MCP · {server}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Deny { reason: Option<String> },
    ApproveOnce,
    ApproveLease { ttl_secs: Option<u64> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStatusInfo {
    pub id: String,
    pub kind: String,
    pub status: VaultStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_factor: Option<SecondFactorChallenge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretApprovalItemInfo {
    pub vault: String,
    pub item_id: String,
    pub item_name: String,
    pub item_kind: ItemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub hosts: Vec<String>,
    pub fields: Vec<String>,
    pub origin_match: OriginMatch,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretApprovalInfo {
    pub agent: String,
    pub target: SecretTarget,
    pub items: Vec<SecretApprovalItemInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultUnlockInfo {
    pub agent: String,
    pub vault: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretRequestKind {
    Approval(SecretApprovalInfo),
    Unlock(VaultUnlockInfo),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRequestInfo {
    pub id: String,
    pub created_at_ms: u64,
    pub request: SecretRequestKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretLeaseInfo {
    pub id: String,
    pub agent: String,
    pub vault: String,
    pub item_id: String,
    pub item_name: String,
    pub target_label: String,
    pub fields: Vec<String>,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretState {
    pub vaults: Vec<VaultStatusInfo>,
    pub pending_requests: Vec<SecretRequestInfo>,
    pub active_leases: Vec<SecretLeaseInfo>,
    /// Default lease duration in seconds used for
    /// `ApprovalDecision::ApproveLease { ttl_secs: None }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintedItemSummary {
    pub vault: String,
    pub name: String,
    pub kind: ItemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username_hint: Option<String>,
    /// Field key -> opaque handle (`bruh_secret_<32hex>/<field>`).
    pub fields: BTreeMap<String, String>,
    pub field_descriptors: Vec<FieldDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultListResult {
    pub items: Vec<MintedItemSummary>,
    pub locked: bool,
    pub vaults: Vec<VaultStatusInfo>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub diagnostics: BTreeMap<String, String>,
}

/// Process-wide registry of configured vault providers.
pub struct VaultHub {
    providers: RwLock<BTreeMap<String, Arc<dyn VaultProvider>>>,
    auto_sync_after: Duration,
    /// Latest automatic sync attempt per vault, with its failure if it failed.
    /// Throttles retries after a failure to one per `auto_sync_after`.
    sync_attempts: Mutex<HashMap<String, SyncAttempt>>,
}

struct SyncAttempt {
    at: Instant,
    error: Option<String>,
}

impl Default for VaultHub {
    fn default() -> Self {
        Self::new()
    }
}

impl VaultHub {
    pub fn new() -> Self {
        Self {
            providers: RwLock::default(),
            auto_sync_after: AUTO_SYNC_AFTER,
            sync_attempts: Mutex::default(),
        }
    }

    /// Override [`AUTO_SYNC_AFTER`] (tests).
    pub fn with_auto_sync_after(mut self, after: Duration) -> Self {
        self.auto_sync_after = after;
        self
    }

    pub fn register(&self, provider: Arc<dyn VaultProvider>) {
        self.providers
            .write()
            .unwrap()
            .insert(provider.id().to_string(), provider);
    }

    pub fn replace_all(&self, providers: BTreeMap<String, Arc<dyn VaultProvider>>) {
        *self.providers.write().unwrap() = providers;
    }

    pub fn remove(&self, id: &str) -> Option<Arc<dyn VaultProvider>> {
        self.providers.write().unwrap().remove(id)
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn VaultProvider>> {
        self.providers.read().unwrap().get(id).cloned()
    }

    pub fn is_empty(&self) -> bool {
        self.providers.read().unwrap().is_empty()
    }

    pub fn len(&self) -> usize {
        self.providers.read().unwrap().len()
    }

    pub fn ids(&self) -> Vec<String> {
        self.providers.read().unwrap().keys().cloned().collect()
    }

    fn snapshot(&self) -> Vec<(String, Arc<dyn VaultProvider>)> {
        self.providers
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    }

    pub async fn status_all(&self) -> Vec<VaultStatusInfo> {
        let providers = self.snapshot();
        let mut out = Vec::with_capacity(providers.len());
        for (id, provider) in providers {
            let status = match provider.status().await {
                Ok(s) => s,
                Err(err) => VaultStatus::Unavailable {
                    reason: err.to_string(),
                },
            };
            let second_factor = provider.second_factor_challenge().await;
            out.push(VaultStatusInfo {
                id,
                kind: provider.kind().to_string(),
                status,
                second_factor,
            });
        }
        out
    }

    pub async fn unlock(
        &self,
        vault_id: &str,
        credential: Option<Zeroizing<String>>,
    ) -> Result<()> {
        let provider = self
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        provider.unlock(credential).await
    }

    pub async fn submit_second_factor(
        &self,
        vault_id: &str,
        provider: SecondFactorProvider,
        code: Zeroizing<String>,
    ) -> Result<()> {
        let p = self
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        p.submit_second_factor(provider, code).await
    }

    pub async fn request_second_factor_email(&self, vault_id: &str) -> Result<()> {
        let p = self
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        p.request_second_factor_email().await
    }

    pub async fn lock(&self, vault_id: &str) -> Result<()> {
        let provider = self
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        provider.lock().await
    }

    pub async fn sync(&self, vault_id: &str) -> Result<()> {
        let provider = self
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        provider.sync().await?;
        self.sync_attempts.lock().unwrap().remove(vault_id);
        Ok(())
    }

    /// Re-sync an unlocked vault whose cache is older than `auto_sync_after`
    /// (or unconditionally with `force`). Best-effort: a failure is returned
    /// as a diagnostic, never as an error, and the cached items stay listed.
    async fn refresh_if_stale(
        &self,
        id: &str,
        provider: &Arc<dyn VaultProvider>,
        force: bool,
    ) -> Option<String> {
        let synced_at = provider.synced_at().await?;
        let now = Instant::now();
        {
            let mut attempts = self.sync_attempts.lock().unwrap();
            let last = attempts.get(id).filter(|a| a.at > synced_at);
            let fresh = now.saturating_duration_since(synced_at) < self.auto_sync_after;
            let retried_recently =
                last.is_some_and(|a| now.saturating_duration_since(a.at) < self.auto_sync_after);
            if !force && (fresh || retried_recently) {
                return last.and_then(|a| a.error.clone());
            }
            attempts.insert(
                id.to_string(),
                SyncAttempt {
                    at: now,
                    error: None,
                },
            );
        }
        match provider.sync().await {
            Ok(()) => {
                self.sync_attempts.lock().unwrap().remove(id);
                None
            }
            Err(err) => {
                let msg = format!(
                    "sync failed ({err}); showing items from the last sync {}s ago",
                    now.saturating_duration_since(synced_at).as_secs()
                );
                if let Some(a) = self.sync_attempts.lock().unwrap().get_mut(id) {
                    a.error = Some(msg.clone());
                }
                Some(msg)
            }
        }
    }

    pub(crate) async fn list_all(
        &self,
        vault: Option<&str>,
        filter: &ListFilter,
        refresh: bool,
    ) -> Result<(
        Vec<VaultItemSummary>,
        Vec<VaultStatusInfo>,
        bool,
        BTreeMap<String, String>,
    )> {
        let targets: Vec<(String, Arc<dyn VaultProvider>)> = match vault {
            Some(id) => {
                let provider = self
                    .get(id)
                    .ok_or_else(|| anyhow!("unknown vault `{id}`"))?;
                vec![(id.to_string(), provider)]
            }
            None => self.snapshot(),
        };

        let mut items = Vec::new();
        let mut statuses = Vec::with_capacity(targets.len());
        let mut diagnostics = BTreeMap::new();
        let mut any_unlocked = false;
        let mut any_locked = false;

        let limit = filter.limit.unwrap_or(50).min(200);
        for (id, provider) in targets {
            let status = match provider.status().await {
                Ok(s) => s,
                Err(err) => VaultStatus::Unavailable {
                    reason: err.to_string(),
                },
            };
            match &status {
                VaultStatus::Unlocked => {
                    any_unlocked = true;
                    let sync_diag = self.refresh_if_stale(&id, &provider, refresh).await;
                    if let Some(diag) = sync_diag {
                        diagnostics.insert(id.clone(), diag);
                    }
                    if items.len() < limit {
                        match provider.list(filter).await {
                            Ok(mut found) => {
                                let remaining = limit.saturating_sub(items.len());
                                found.truncate(remaining);
                                items.extend(found);
                            }
                            Err(err) => {
                                let second_factor = provider.second_factor_challenge().await;
                                statuses.push(VaultStatusInfo {
                                    id,
                                    kind: provider.kind().to_string(),
                                    status: VaultStatus::Locked {
                                        reason: err.to_string(),
                                        can_unlock_interactive: true,
                                    },
                                    second_factor,
                                });
                                any_locked = true;
                                continue;
                            }
                        }
                    }
                }
                VaultStatus::Locked { .. } => {
                    any_locked = true;
                }
                VaultStatus::Unavailable { .. } => {}
            }
            if let Some(diag) = provider.diagnostic().await {
                diagnostics
                    .entry(id.clone())
                    .and_modify(|d: &mut String| {
                        d.push_str("; ");
                        d.push_str(&diag);
                    })
                    .or_insert(diag);
            }
            let second_factor = provider.second_factor_challenge().await;
            statuses.push(VaultStatusInfo {
                id,
                kind: provider.kind().to_string(),
                status,
                second_factor,
            });
        }

        let locked = any_locked && !any_unlocked;
        Ok((items, statuses, locked, diagnostics))
    }
}

#[derive(Debug, Clone)]
pub struct AuthorizedSecrets {
    agent: String,
    target: SecretTarget,
    entries: Vec<(String, HandleEntry)>,
}

impl AuthorizedSecrets {
    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn target(&self) -> &SecretTarget {
        &self.target
    }

    pub fn handles(&self) -> Vec<String> {
        self.entries.iter().map(|(h, _)| h.clone()).collect()
    }
}

#[async_trait]
pub trait SecretResolver: Send + Sync {
    fn contains_active_handle(&self, value: &serde_json::Value) -> bool;
    fn contains_active_handle_str(&self, text: &str) -> bool;
    fn extract_handles(&self, value: &serde_json::Value) -> Vec<String>;
    fn extract_handles_str(&self, text: &str) -> Vec<String>;
    async fn authorize(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<AuthorizedSecrets>;
    async fn resolve_authorized(
        &self,
        authorized: &AuthorizedSecrets,
    ) -> Result<Vec<ResolvedField>>;
    async fn authorize_and_resolve(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<Vec<ResolvedField>>;
    async fn inspect_output(
        &self,
        agent: &str,
        tool: &str,
        resolved: &[ResolvedField],
        done: Done,
    ) -> Done;
}

#[derive(Debug, Clone)]
struct HandleEntry {
    vault: String,
    item_id: String,
    item_name: String,
    field_key: String,
    kind: FieldKind,
    sensitive: bool,
}

enum PendingReply {
    Approval(oneshot::Sender<ApprovalDecision>),
    Unlock(oneshot::Sender<Result<(), String>>),
}

struct PendingEntry {
    info: SecretRequestInfo,
    reply: PendingReply,
}

#[derive(Clone)]
struct LeaseEntry {
    id: String,
    agent: String,
    vault: String,
    item_id: String,
    item_name: String,
    target_scope: String,
    target_label: String,
    allowed_fields: HashSet<String>,
    expires_at: Instant,
}

#[derive(Default)]
struct BrokerState {
    /// `(vault, item_id)` -> 32-hex-char session token.
    item_tokens: HashMap<(String, String), String>,
    /// Full handle (`bruh_secret_<32hex>/<field>`) -> descriptor.
    handles: HashMap<String, HandleEntry>,
    /// Pending approval or unlock prompts keyed by request ID.
    pending: BTreeMap<String, PendingEntry>,
    /// Active target/origin-scoped approval leases.
    leases: Vec<LeaseEntry>,
}

impl BrokerState {
    fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.leases.len();
        self.leases.retain(|l| l.expires_at > now);
        self.leases.len() != before
    }
}

struct BrokerInner {
    hub: Arc<VaultHub>,
    default_ttl: Duration,
    /// Upper bound for awaiting a human answer to an approval/unlock prompt.
    prompt_timeout: Duration,
    guards: Vec<Arc<dyn SecretOutputGuard>>,
    state: Mutex<BrokerState>,
    notify_tx: watch::Sender<u64>,
}

impl BrokerInner {
    fn bump(&self) {
        self.notify_tx.send_modify(|v| *v += 1);
    }
}

/// RAII guard that removes a pending request from `BrokerState` and notifies
/// watchers if the awaiting future is dropped/cancelled before resolution.
struct PendingRequestGuard {
    inner: Arc<BrokerInner>,
    request_id: String,
    active: bool,
}

impl PendingRequestGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let removed = self
            .inner
            .state
            .lock()
            .unwrap()
            .pending
            .remove(&self.request_id)
            .is_some();
        if removed {
            self.inner.bump();
        }
    }
}

/// Per-conversation coordinator owning session handle minting, pending approval
/// and unlock prompts, target/origin-scoped leases, and output leak guards.
#[derive(Clone)]
pub struct SecretBroker {
    inner: Arc<BrokerInner>,
}

impl SecretBroker {
    pub fn new(hub: Arc<VaultHub>) -> Self {
        Self::with_guards(
            hub,
            Duration::from_secs(DEFAULT_LEASE_TTL_SECS),
            vec![Arc::new(DeterministicLeakGuard::default())],
        )
    }

    pub fn with_default_ttl(hub: Arc<VaultHub>, default_ttl: Duration) -> Self {
        Self::with_guards(
            hub,
            default_ttl,
            vec![Arc::new(DeterministicLeakGuard::default())],
        )
    }

    pub fn with_guards(
        hub: Arc<VaultHub>,
        default_ttl: Duration,
        guards: Vec<Arc<dyn SecretOutputGuard>>,
    ) -> Self {
        let (notify_tx, _) = watch::channel(0u64);
        let default_ttl = default_ttl.clamp(
            Duration::from_millis(1),
            Duration::from_secs(MAX_LEASE_TTL_SECS),
        );
        Self {
            inner: Arc::new(BrokerInner {
                hub,
                default_ttl,
                prompt_timeout: Duration::from_secs(DEFAULT_PROMPT_TIMEOUT_SECS),
                guards,
                state: Mutex::new(BrokerState::default()),
                notify_tx,
            }),
        }
    }

    /// Overrides how long approval/unlock prompts wait for the human
    /// (default [`DEFAULT_PROMPT_TIMEOUT_SECS`]). Must be called before the
    /// broker is cloned or shared.
    pub fn with_prompt_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_prompt_timeout must be called before the broker is shared")
            .prompt_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn hub(&self) -> &Arc<VaultHub> {
        &self.inner.hub
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.notify_tx.subscribe()
    }

    pub fn for_agent(&self, agent: impl Into<String>) -> Arc<AgentSecretResolver> {
        Arc::new(AgentSecretResolver {
            inner: Arc::clone(&self.inner),
            agent: agent.into(),
        })
    }

    pub fn tools_for_agent(&self, agent: impl Into<String>) -> ToolSet {
        tools::build_tool_set(self.clone(), agent.into())
    }

    pub fn register_nested(
        &self,
        registry: &Registry,
        agent: impl Into<String>,
    ) -> std::result::Result<(), Rejected> {
        let defs = registry.register_set(self.tools_for_agent(agent))?;
        defs.set_exposure(Exposure::Nested)?;
        Ok(())
    }

    /// Mint or reuse a session-scoped opaque handle (`bruh_secret_<32hex>/<field>`).
    pub fn mint_handle(&self, item: &VaultItemSummary, field: &FieldDescriptor) -> String {
        let mut state = self.inner.state.lock().unwrap();
        Self::mint_handle_locked(&mut state, item, field)
    }

    fn mint_handle_locked(
        state: &mut BrokerState,
        item: &VaultItemSummary,
        field: &FieldDescriptor,
    ) -> String {
        let token = state
            .item_tokens
            .entry((item.vault.clone(), item.id.clone()))
            .or_insert_with(|| Uuid::new_v4().simple().to_string())
            .clone();

        let handle = format!("{HANDLE_PREFIX}{token}/{}", field.key);
        state
            .handles
            .entry(handle.clone())
            .or_insert_with(|| HandleEntry {
                vault: item.vault.clone(),
                item_id: item.id.clone(),
                item_name: item.name.clone(),
                field_key: field.key.clone(),
                kind: field.kind,
                sensitive: field.sensitive,
            });
        handle
    }

    /// List items, re-syncing unlocked vaults whose cache is stale (see
    /// [`AUTO_SYNC_AFTER`]).
    pub async fn list(&self, vault: Option<&str>, filter: &ListFilter) -> Result<VaultListResult> {
        self.list_with_refresh(vault, filter, false).await
    }

    /// [`Self::list`], with `refresh` forcing the sync regardless of age.
    pub async fn list_with_refresh(
        &self,
        vault: Option<&str>,
        filter: &ListFilter,
        refresh: bool,
    ) -> Result<VaultListResult> {
        let (summaries, vaults, locked, diagnostics) =
            self.inner.hub.list_all(vault, filter, refresh).await?;
        let mut state = self.inner.state.lock().unwrap();
        let mut items = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let mut fields = BTreeMap::new();
            for desc in &summary.fields {
                let handle = Self::mint_handle_locked(&mut state, &summary, desc);
                fields.insert(desc.key.clone(), handle);
            }
            items.push(MintedItemSummary {
                vault: summary.vault,
                name: summary.name,
                kind: summary.kind,
                folder: summary.folder,
                hosts: summary.hosts,
                username_hint: summary.username_hint,
                fields,
                field_descriptors: summary.fields,
            });
        }
        Ok(VaultListResult {
            items,
            locked,
            vaults,
            diagnostics,
        })
    }

    pub fn contains_active_handle(&self, value: &serde_json::Value) -> bool {
        let state = self.inner.state.lock().unwrap();
        value_has_active_handle(value, &state.handles)
    }

    pub fn contains_active_handle_str(&self, text: &str) -> bool {
        let state = self.inner.state.lock().unwrap();
        !extract_handles_from_str(text, &state.handles).is_empty()
    }

    /// Return all unique active handles found in `value`, in encounter order.
    pub fn extract_handles(&self, value: &serde_json::Value) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        collect_handles_from_json(value, &state.handles, &mut seen, &mut out);
        out
    }

    /// Return all unique active handles found in `text`, in encounter order.
    pub fn extract_handles_str(&self, text: &str) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for h in extract_handles_from_str(text, &state.handles) {
            if seen.insert(h.clone()) {
                out.push(h);
            }
        }
        out
    }

    pub async fn state(&self) -> SecretState {
        let vaults = self.inner.hub.status_all().await;
        let now = Instant::now();
        let mut state = self.inner.state.lock().unwrap();
        let expired = state.prune_expired(now);
        let pending_requests = state.pending.values().map(|p| p.info.clone()).collect();
        let active_leases = state
            .leases
            .iter()
            .map(|l| {
                let mut fields: Vec<String> = l.allowed_fields.iter().cloned().collect();
                fields.sort();
                SecretLeaseInfo {
                    id: l.id.clone(),
                    agent: l.agent.clone(),
                    vault: l.vault.clone(),
                    item_id: l.item_id.clone(),
                    item_name: l.item_name.clone(),
                    target_label: l.target_label.clone(),
                    fields,
                    expires_in_secs: l.expires_at.saturating_duration_since(now).as_secs(),
                }
            })
            .collect();
        drop(state);
        if expired {
            self.inner.bump();
        }
        SecretState {
            vaults,
            pending_requests,
            active_leases,
            default_ttl_secs: Some(self.inner.default_ttl.as_secs().max(1)),
        }
    }

    pub fn pending_requests(&self) -> Vec<SecretRequestInfo> {
        self.inner
            .state
            .lock()
            .unwrap()
            .pending
            .values()
            .map(|p| p.info.clone())
            .collect()
    }

    pub fn resolve_request(&self, request_id: &str, decision: ApprovalDecision) -> Result<()> {
        let entry = self
            .inner
            .state
            .lock()
            .unwrap()
            .pending
            .remove(request_id)
            .ok_or_else(|| {
                anyhow!("secret request `{request_id}` not found or already resolved")
            })?;
        self.inner.bump();
        match entry.reply {
            PendingReply::Approval(tx) => {
                let _ = tx.send(decision);
            }
            PendingReply::Unlock(tx) => {
                let res = match decision {
                    ApprovalDecision::Deny { reason } => {
                        Err(reason.unwrap_or_else(|| "vault unlock cancelled".into()))
                    }
                    _ => Err("unlock requests must be completed via unlock_vault".into()),
                };
                let _ = tx.send(res);
            }
        }
        Ok(())
    }

    pub async fn request_unlock(
        &self,
        agent: &str,
        vault_id: &str,
        reason: impl Into<String>,
    ) -> Result<()> {
        let provider = self
            .inner
            .hub
            .get(vault_id)
            .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?;
        match provider.status().await? {
            VaultStatus::Unlocked => return Ok(()),
            VaultStatus::Unavailable { reason } => {
                bail!("vault `{vault_id}` unavailable: {reason}")
            }
            VaultStatus::Locked {
                can_unlock_interactive: false,
                reason,
            } => bail!("vault `{vault_id}` cannot be unlocked interactively: {reason}"),
            VaultStatus::Locked {
                can_unlock_interactive: true,
                ..
            } => {}
        }

        let (tx, rx) = oneshot::channel();
        let request_id = Uuid::new_v4().to_string();
        let info = SecretRequestInfo {
            id: request_id.clone(),
            created_at_ms: now_ms(),
            request: SecretRequestKind::Unlock(VaultUnlockInfo {
                agent: agent.to_string(),
                vault: vault_id.to_string(),
                reason: reason.into(),
            }),
        };

        {
            let mut state = self.inner.state.lock().unwrap();
            state.pending.insert(
                request_id.clone(),
                PendingEntry {
                    info,
                    reply: PendingReply::Unlock(tx),
                },
            );
        }
        self.inner.bump();

        let mut guard = PendingRequestGuard {
            inner: Arc::clone(&self.inner),
            request_id,
            active: true,
        };

        let outcome = match tokio::time::timeout(self.inner.prompt_timeout, rx).await {
            Ok(outcome) => {
                guard.disarm();
                outcome
            }
            Err(_) => {
                // Still armed: dropping the guard withdraws the prompt and notifies watchers.
                drop(guard);
                bail!(
                    "vault `{vault_id}` unlock was not answered within {}; the prompt was withdrawn. \
                     Ask the user to unlock the vault in bruh (shield pill → Vaults) and retry.",
                    fmt_wait(self.inner.prompt_timeout)
                );
            }
        };
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => bail!("{msg}"),
            Err(_) => bail!("unlock request was cancelled"),
        }
    }

    pub async fn unlock_vault(
        &self,
        vault_id: &str,
        credential: Option<Zeroizing<String>>,
    ) -> Result<()> {
        self.inner.hub.unlock(vault_id, credential).await?;
        let unlocked = matches!(
            self.inner
                .hub
                .get(vault_id)
                .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?
                .status()
                .await?,
            VaultStatus::Unlocked
        );
        if unlocked {
            self.complete_pending_unlocks(vault_id);
        }
        self.inner.bump();
        Ok(())
    }

    pub async fn submit_second_factor(
        &self,
        vault_id: &str,
        provider: SecondFactorProvider,
        code: Zeroizing<String>,
    ) -> Result<()> {
        self.inner
            .hub
            .submit_second_factor(vault_id, provider, code)
            .await?;
        let unlocked = matches!(
            self.inner
                .hub
                .get(vault_id)
                .ok_or_else(|| anyhow!("unknown vault `{vault_id}`"))?
                .status()
                .await?,
            VaultStatus::Unlocked
        );
        if unlocked {
            self.complete_pending_unlocks(vault_id);
        }
        self.inner.bump();
        Ok(())
    }

    pub async fn request_second_factor_email(&self, vault_id: &str) -> Result<()> {
        self.inner.hub.request_second_factor_email(vault_id).await?;
        self.inner.bump();
        Ok(())
    }

    fn complete_pending_unlocks(&self, vault_id: &str) {
        let senders: Vec<oneshot::Sender<Result<(), String>>> = {
            let mut state = self.inner.state.lock().unwrap();
            let matching_ids: Vec<String> = state
                .pending
                .iter()
                .filter_map(|(id, entry)| match &entry.info.request {
                    SecretRequestKind::Unlock(u) if u.vault == vault_id => Some(id.clone()),
                    _ => None,
                })
                .collect();
            let mut out = Vec::with_capacity(matching_ids.len());
            for id in matching_ids {
                if let Some(entry) = state.pending.remove(&id)
                    && let PendingReply::Unlock(tx) = entry.reply
                {
                    out.push(tx);
                }
            }
            out
        };
        for tx in senders {
            let _ = tx.send(Ok(()));
        }
    }

    pub async fn lock_vault(&self, vault_id: &str) -> Result<()> {
        self.inner.hub.lock(vault_id).await?;
        {
            let mut state = self.inner.state.lock().unwrap();
            state.leases.retain(|l| l.vault != vault_id);
        }
        self.inner.bump();
        Ok(())
    }

    pub async fn sync_vault(&self, vault_id: &str) -> Result<()> {
        self.inner.hub.sync(vault_id).await?;
        self.inner.bump();
        Ok(())
    }

    pub fn revoke_lease(&self, lease_id: &str) -> bool {
        let removed = {
            let mut state = self.inner.state.lock().unwrap();
            let before = state.leases.len();
            state.leases.retain(|l| l.id != lease_id);
            state.leases.len() != before
        };
        if removed {
            self.inner.bump();
        }
        removed
    }

    pub fn revoke_by_ref(&self, reference: Option<&str>) -> usize {
        let removed = {
            let mut state = self.inner.state.lock().unwrap();
            let before = state.leases.len();
            match reference.map(str::trim).filter(|s| !s.is_empty()) {
                None => state.leases.clear(),
                Some(r) => {
                    if let Some(entry) = state.handles.get(r).cloned() {
                        state
                            .leases
                            .retain(|l| !(l.vault == entry.vault && l.item_id == entry.item_id));
                    } else if let Some(rest) = r.strip_prefix(HANDLE_PREFIX) {
                        let token = rest.split('/').next().unwrap_or(rest);
                        if let Some(((vault, item_id), _)) = state
                            .item_tokens
                            .iter()
                            .find(|(_, tok)| tok.as_str() == token)
                            .map(|(k, v)| (k.clone(), v.clone()))
                        {
                            state
                                .leases
                                .retain(|l| !(l.vault == vault && l.item_id == item_id));
                        } else {
                            state.leases.retain(|l| l.id != r);
                        }
                    } else {
                        state.leases.retain(|l| l.id != r);
                    }
                }
            }
            before - state.leases.len()
        };
        if removed > 0 {
            self.inner.bump();
        }
        removed
    }

    pub async fn authorize(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<AuthorizedSecrets> {
        authorize_inner(&self.inner, agent, target, handles).await
    }

    pub async fn resolve_authorized(
        &self,
        authorized: &AuthorizedSecrets,
    ) -> Result<Vec<ResolvedField>> {
        resolve_authorized_inner(&self.inner, authorized).await
    }

    pub async fn authorize_and_resolve(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<Vec<ResolvedField>> {
        let authorized = self.authorize(agent, target, handles).await?;
        self.resolve_authorized(&authorized).await
    }

    pub async fn inspect_output(
        &self,
        agent: &str,
        tool: &str,
        resolved: &[ResolvedField],
        done: Done,
    ) -> Done {
        inspect_output_inner(&self.inner, agent, tool, resolved, done).await
    }
}

pub struct AgentSecretResolver {
    inner: Arc<BrokerInner>,
    agent: String,
}

#[async_trait]
impl SecretResolver for AgentSecretResolver {
    fn contains_active_handle(&self, value: &serde_json::Value) -> bool {
        let state = self.inner.state.lock().unwrap();
        value_has_active_handle(value, &state.handles)
    }

    fn contains_active_handle_str(&self, text: &str) -> bool {
        let state = self.inner.state.lock().unwrap();
        !extract_handles_from_str(text, &state.handles).is_empty()
    }

    fn extract_handles(&self, value: &serde_json::Value) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        collect_handles_from_json(value, &state.handles, &mut seen, &mut out);
        out
    }

    fn extract_handles_str(&self, text: &str) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for h in extract_handles_from_str(text, &state.handles) {
            if seen.insert(h.clone()) {
                out.push(h);
            }
        }
        out
    }

    async fn authorize(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<AuthorizedSecrets> {
        let effective_agent = if agent.is_empty() {
            self.agent.as_str()
        } else {
            agent
        };
        authorize_inner(&self.inner, effective_agent, target, handles).await
    }

    async fn resolve_authorized(
        &self,
        authorized: &AuthorizedSecrets,
    ) -> Result<Vec<ResolvedField>> {
        resolve_authorized_inner(&self.inner, authorized).await
    }

    async fn authorize_and_resolve(
        &self,
        agent: &str,
        target: SecretTarget,
        handles: &[String],
    ) -> Result<Vec<ResolvedField>> {
        let authorized = self.authorize(agent, target, handles).await?;
        self.resolve_authorized(&authorized).await
    }

    async fn inspect_output(
        &self,
        agent: &str,
        tool: &str,
        resolved: &[ResolvedField],
        done: Done,
    ) -> Done {
        let effective_agent = if agent.is_empty() {
            self.agent.as_str()
        } else {
            agent
        };
        inspect_output_inner(&self.inner, effective_agent, tool, resolved, done).await
    }
}

async fn authorize_inner(
    inner: &Arc<BrokerInner>,
    agent: &str,
    target: SecretTarget,
    handles: &[String],
) -> Result<AuthorizedSecrets> {
    if handles.is_empty() {
        return Ok(AuthorizedSecrets {
            agent: agent.to_string(),
            target,
            entries: Vec::new(),
        });
    }

    if let SecretTarget::Browser {
        origin,
        tls_verified,
    } = &target
        && !tls_verified
        && origin.to_ascii_lowercase().starts_with("https://")
    {
        bail!(
            "refusing secret injection into HTTPS origin `{origin}` while ignore_https_errors is enabled"
        );
    }

    let mut unique_handles = Vec::new();
    let mut seen_handles = HashSet::new();
    for h in handles {
        if seen_handles.insert(h.clone()) {
            unique_handles.push(h.clone());
        }
    }

    let entries: Vec<(String, HandleEntry)> = {
        let state = inner.state.lock().unwrap();
        let mut out = Vec::with_capacity(unique_handles.len());
        for h in &unique_handles {
            let entry = state
                .handles
                .get(h)
                .cloned()
                .ok_or_else(|| anyhow!("unknown or inactive secret handle `{h}`"))?;
            out.push((h.clone(), entry));
        }
        out
    };

    // Group requested fields by `(vault, item_id)`: items in encounter order,
    // fields sorted so approval prompts are deterministic.
    let mut item_groups: Vec<(String, String, String, Vec<String>)> = Vec::new();
    let mut group_idx: HashMap<(String, String), usize> = HashMap::new();
    for (_, entry) in &entries {
        let key = (entry.vault.clone(), entry.item_id.clone());
        if let Some(&idx) = group_idx.get(&key) {
            if !item_groups[idx].3.contains(&entry.field_key) {
                item_groups[idx].3.push(entry.field_key.clone());
            }
        } else {
            group_idx.insert(key, item_groups.len());
            item_groups.push((
                entry.vault.clone(),
                entry.item_id.clone(),
                entry.item_name.clone(),
                vec![entry.field_key.clone()],
            ));
        }
    }
    for group in &mut item_groups {
        group.3.sort();
    }

    let target_scope = target.scope_key();
    let all_leased = {
        let now = Instant::now();
        let mut state = inner.state.lock().unwrap();
        let expired = state.prune_expired(now);
        let ok = item_groups.iter().all(|(vault, item_id, _, fields)| {
            state.leases.iter().any(|l| {
                l.agent == agent
                    && l.vault == *vault
                    && l.item_id == *item_id
                    && l.target_scope == target_scope
                    && fields.iter().all(|f| l.allowed_fields.contains(f))
            })
        });
        drop(state);
        if expired {
            inner.bump();
        }
        ok
    };

    if !all_leased {
        let mut approval_items = Vec::with_capacity(item_groups.len());
        for (vault_id, item_id, _, fields) in &item_groups {
            let provider = inner
                .hub
                .get(vault_id)
                .ok_or_else(|| anyhow!("vault `{vault_id}` is not configured"))?;
            let view = provider.inspect_for_approval(item_id).await?;
            let (origin_match, warnings) = match &target {
                SecretTarget::Browser { origin, .. } => check_origin_match(origin, &view.hosts),
                SecretTarget::Tool { name, .. } => (
                    OriginMatch::ExternalTool,
                    vec![format!(
                        "External tool `{name}` will receive plaintext secret value(s)."
                    )],
                ),
                SecretTarget::Elicitation { server, .. } => (
                    OriginMatch::ExternalTool,
                    vec![format!(
                        "MCP server `{server}` will receive plaintext secret value(s)."
                    )],
                ),
            };
            approval_items.push(SecretApprovalItemInfo {
                vault: view.vault,
                item_id: view.id,
                item_name: view.name,
                item_kind: view.kind,
                folder: view.folder,
                username: view.username,
                hosts: view.hosts,
                fields: fields.clone(),
                origin_match,
                warnings,
            });
        }

        let (tx, rx) = oneshot::channel();
        let request_id = Uuid::new_v4().to_string();
        let info = SecretRequestInfo {
            id: request_id.clone(),
            created_at_ms: now_ms(),
            request: SecretRequestKind::Approval(SecretApprovalInfo {
                agent: agent.to_string(),
                target: target.clone(),
                items: approval_items,
            }),
        };

        {
            let mut state = inner.state.lock().unwrap();
            state.pending.insert(
                request_id.clone(),
                PendingEntry {
                    info,
                    reply: PendingReply::Approval(tx),
                },
            );
        }
        inner.bump();

        let mut guard = PendingRequestGuard {
            inner: Arc::clone(inner),
            request_id,
            active: true,
        };

        let decision = match tokio::time::timeout(inner.prompt_timeout, rx).await {
            Ok(decision) => {
                guard.disarm();
                decision
            }
            Err(_) => {
                // Still armed: dropping the guard withdraws the prompt and notifies watchers.
                drop(guard);
                let items = item_groups
                    .iter()
                    .map(|(_, _, name, fields)| format!("`{name}` ({})", fields.join(", ")))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "secret approval for {items} → {} was not answered within {}; the prompt was withdrawn. \
                     Ask the user to approve it in this conversation (\"Secret approval requested\" card / shield pill) and retry; \
                     \"Approve 5m\" also covers the follow-up steps of a sign-in.",
                    target.label(),
                    fmt_wait(inner.prompt_timeout)
                );
            }
        };

        match decision {
            Ok(ApprovalDecision::ApproveOnce) => {}
            Ok(ApprovalDecision::ApproveLease { ttl_secs }) => {
                let ttl = match ttl_secs {
                    Some(secs) => Duration::from_secs(secs.clamp(1, MAX_LEASE_TTL_SECS)),
                    None => inner.default_ttl.clamp(
                        Duration::from_millis(1),
                        Duration::from_secs(MAX_LEASE_TTL_SECS),
                    ),
                };
                let now = Instant::now();
                let expires_at = now
                    .checked_add(ttl)
                    .unwrap_or_else(|| now + Duration::from_secs(MAX_LEASE_TTL_SECS));
                let target_label = target.label();
                {
                    let mut state = inner.state.lock().unwrap();
                    for (vault, item_id, item_name, fields) in &item_groups {
                        if let Some(existing) = state.leases.iter_mut().find(|l| {
                            l.agent == agent
                                && l.vault == *vault
                                && l.item_id == *item_id
                                && l.target_scope == target_scope
                        }) {
                            existing.allowed_fields.extend(fields.iter().cloned());
                            existing.expires_at = expires_at;
                            existing.item_name = item_name.clone();
                            existing.target_label = target_label.clone();
                        } else {
                            state.leases.push(LeaseEntry {
                                id: Uuid::new_v4().to_string(),
                                agent: agent.to_string(),
                                vault: vault.clone(),
                                item_id: item_id.clone(),
                                item_name: item_name.clone(),
                                target_scope: target_scope.clone(),
                                target_label: target_label.clone(),
                                allowed_fields: fields.iter().cloned().collect(),
                                expires_at,
                            });
                        }
                    }
                }
                inner.bump();
            }
            Ok(ApprovalDecision::Deny { reason }) => match reason {
                Some(r) if !r.trim().is_empty() => bail!("secret access denied by user: {r}"),
                _ => bail!("secret access denied by user"),
            },
            Err(_) => bail!("secret approval request was cancelled"),
        }
    }

    Ok(AuthorizedSecrets {
        agent: agent.to_string(),
        target,
        entries,
    })
}

/// Human-readable prompt timeout for error messages ("3m", "90s", "50ms").
fn fmt_wait(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        format!("{}ms", d.as_millis())
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

async fn resolve_authorized_inner(
    inner: &Arc<BrokerInner>,
    authorized: &AuthorizedSecrets,
) -> Result<Vec<ResolvedField>> {
    let mut resolved = Vec::with_capacity(authorized.entries.len());
    for (handle, entry) in &authorized.entries {
        let provider = inner
            .hub
            .get(&entry.vault)
            .ok_or_else(|| anyhow!("vault `{}` is not configured", entry.vault))?;
        let value = provider
            .resolve_field(&entry.item_id, &entry.field_key)
            .await?;
        resolved.push(ResolvedField {
            handle: handle.clone(),
            vault: entry.vault.clone(),
            item_id: entry.item_id.clone(),
            item_name: entry.item_name.clone(),
            field_key: entry.field_key.clone(),
            kind: entry.kind,
            sensitive: entry.sensitive,
            value,
        });
    }

    Ok(resolved)
}

async fn inspect_output_inner(
    inner: &BrokerInner,
    agent: &str,
    tool: &str,
    resolved: &[ResolvedField],
    done: Done,
) -> Done {
    let ctx = GuardContext {
        agent,
        tool_name: tool,
        secrets: resolved,
    };
    scrub_or_block_for_tool(&inner.guards, &ctx, done).await
}

fn value_has_active_handle(
    value: &serde_json::Value,
    handles: &HashMap<String, HandleEntry>,
) -> bool {
    match value {
        serde_json::Value::String(s) => !extract_handles_from_str(s, handles).is_empty(),
        serde_json::Value::Array(items) => {
            items.iter().any(|v| value_has_active_handle(v, handles))
        }
        serde_json::Value::Object(map) => map.iter().any(|(k, v)| {
            !extract_handles_from_str(k, handles).is_empty() || value_has_active_handle(v, handles)
        }),
        _ => false,
    }
}

fn collect_handles_from_json(
    value: &serde_json::Value,
    handles: &HashMap<String, HandleEntry>,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    match value {
        serde_json::Value::String(s) => {
            for h in extract_handles_from_str(s, handles) {
                if seen.insert(h.clone()) {
                    out.push(h);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                collect_handles_from_json(v, handles, seen, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                for h in extract_handles_from_str(k, handles) {
                    if seen.insert(h.clone()) {
                        out.push(h);
                    }
                }
                collect_handles_from_json(v, handles, seen, out);
            }
        }
        _ => {}
    }
}

fn extract_handles_from_str(text: &str, handles: &HashMap<String, HandleEntry>) -> Vec<String> {
    if !text.contains(HANDLE_PREFIX) {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(HANDLE_PREFIX) {
        let start = search_from + rel;
        let after_prefix = &text[start + HANDLE_PREFIX.len()..];
        let hex_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if (16..=32).contains(&hex_len) && after_prefix.as_bytes().get(hex_len) == Some(&b'/') {
            let field_start = start + HANDLE_PREFIX.len() + hex_len + 1;
            let field_rest = &text[field_start..];
            let field_len = field_rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
                .count();
            if field_len > 0 {
                let mut end = field_start + field_len;
                while end > field_start {
                    let candidate = &text[start..end];
                    if handles.contains_key(candidate) {
                        found.push(candidate.to_string());
                        break;
                    }
                    // Strip trailing sentence punctuation (e.g., `.` or `:` or `-`) if needed.
                    if matches!(text.as_bytes()[end - 1], b'.' | b':' | b'-') {
                        end -= 1;
                    } else {
                        break;
                    }
                }
            }
        }
        search_from = start + HANDLE_PREFIX.len();
    }
    found
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::MemoryVault;

    fn make_hub_and_broker(ttl: Duration) -> (Arc<VaultHub>, Arc<SecretBroker>) {
        let vault = Arc::new(MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "gh_secret_pw",
            Some("424242"),
        );
        vault.insert_login(
            "gl",
            "GitLab",
            ["https://gitlab.com"],
            "bob@example.com",
            "gl_secret_pw",
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::with_default_ttl(hub.clone(), ttl));
        (hub, broker)
    }

    #[tokio::test]
    async fn handle_minting_and_active_detection() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(300));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        assert_eq!(listed.items.len(), 2);

        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw_handle = &gh.fields["password"];
        assert!(pw_handle.starts_with(HANDLE_PREFIX));
        let token = pw_handle
            .strip_prefix(HANDLE_PREFIX)
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));

        // Re-listing returns stable session handle for the same item/field.
        let listed2 = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh2 = listed2.items.iter().find(|i| i.name == "GitHub").unwrap();
        assert_eq!(gh2.fields["password"], *pw_handle);

        assert!(broker.contains_active_handle_str(&format!("Bearer {pw_handle}.")));
        assert!(!broker.contains_active_handle_str("bruh_secret_deadbeef12345678/password"));
        assert!(broker.contains_active_handle(&serde_json::json!({ "nested": [pw_handle] })));

        // Object keys containing handles are both detected and extracted consistently.
        let obj_key_val = serde_json::json!({ format!("h_{pw_handle}"): "v" });
        assert!(broker.contains_active_handle(&obj_key_val));
        assert_eq!(
            broker.extract_handles(&obj_key_val),
            vec![pw_handle.clone()]
        );
        assert_eq!(
            broker.extract_handles_str(&format!("prefix {pw_handle} suffix")),
            vec![pw_handle.clone()]
        );
    }

    #[tokio::test]
    async fn approval_deny_and_first_resolver_wins_race() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(300));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw = gh.fields["password"].clone();

        let mut rx = broker.subscribe();
        let broker_clone = broker.clone();
        let pw_clone = pw.clone();
        let req_fut = tokio::spawn(async move {
            broker_clone
                .authorize_and_resolve(
                    "root",
                    SecretTarget::Browser {
                        origin: "https://github.com".into(),
                        tls_verified: true,
                    },
                    &[pw_clone],
                )
                .await
        });

        let req_id = loop {
            let state = broker.state().await;
            if let Some(req) = state.pending_requests.first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };

        // Two concurrent resolvers race; only the first succeeds.
        let r1 = broker.resolve_request(
            &req_id,
            ApprovalDecision::Deny {
                reason: Some("no".into()),
            },
        );
        let r2 = broker.resolve_request(&req_id, ApprovalDecision::ApproveOnce);
        assert!(r1.is_ok() ^ r2.is_ok());

        let err = req_fut.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("denied"), "{err}");
    }

    #[tokio::test]
    async fn unanswered_approval_times_out_withdraws_prompt_and_explains() {
        let (hub, _) = make_hub_and_broker(Duration::from_secs(300));
        let broker = SecretBroker::with_default_ttl(hub, Duration::from_secs(300))
            .with_prompt_timeout(Duration::from_millis(50));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw = gh.fields["password"].clone();

        let err = broker
            .authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                std::slice::from_ref(&pw),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not answered within 50ms"), "{err}");
        assert!(err.contains("`GitHub` (password)"), "{err}");
        assert!(err.contains("Browser · https://github.com"), "{err}");
        assert!(err.contains("Ask the user"), "{err}");
        assert!(!err.contains("gh_secret_pw"), "{err}");
        // The prompt is gone from the UI state and no lease was created.
        let state = broker.state().await;
        assert!(state.pending_requests.is_empty());
        assert!(state.active_leases.is_empty());

        // An answer within the bound still works as before.
        let broker = Arc::new(broker);
        let mut rx = broker.subscribe();
        let b = broker.clone();
        let task = tokio::spawn(async move {
            b.authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[pw],
            )
            .await
        });
        let id = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&id, ApprovalDecision::ApproveOnce)
            .unwrap();
        let resolved = task.await.unwrap().unwrap();
        assert_eq!(resolved.len(), 1);
    }

    #[tokio::test]
    async fn unanswered_unlock_times_out_and_withdraws_prompt() {
        let hub = Arc::new(VaultHub::new());
        hub.register(Arc::new(MemoryVault::locked("bw", "master")));
        let broker = SecretBroker::new(hub).with_prompt_timeout(Duration::from_millis(50));
        let err = broker
            .request_unlock("root", "bw", "list logins")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("vault `bw` unlock was not answered within 50ms"),
            "{err}"
        );
        assert!(broker.pending_requests().is_empty());
    }

    #[test]
    fn prompt_timeout_formatting() {
        assert_eq!(fmt_wait(Duration::from_millis(50)), "50ms");
        assert_eq!(fmt_wait(Duration::from_secs(45)), "45s");
        assert_eq!(fmt_wait(Duration::from_secs(180)), "3m");
        assert_eq!(fmt_wait(Duration::from_secs(150)), "2m30s");
    }

    #[tokio::test]
    async fn raii_drop_withdraws_pending_prompt() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(300));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw = listed.items[0].fields["password"].clone();

        let mut rx = broker.subscribe();
        let broker_clone = broker.clone();
        let task = tokio::spawn(async move {
            broker_clone
                .authorize_and_resolve(
                    "root",
                    SecretTarget::Tool {
                        name: "bash".into(),
                        summary: "echo".into(),
                    },
                    &[pw],
                )
                .await
        });

        loop {
            if !broker.pending_requests().is_empty() {
                break;
            }
            rx.changed().await.unwrap();
        }
        assert_eq!(broker.pending_requests().len(), 1);

        // Cancel the task: Drop guard must immediately withdraw the pending request.
        task.abort();
        let _ = task.await;
        assert!(broker.pending_requests().is_empty());
    }

    #[tokio::test]
    async fn lease_caching_origin_mismatch_revocation_and_ttl_expiry() {
        let (_, broker) = make_hub_and_broker(Duration::from_millis(80));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw = gh.fields["password"].clone();
        let totp = gh.fields["totp"].clone();

        // Approve lease for https://github.com on agent "root"
        let mut rx = broker.subscribe();
        let b2 = broker.clone();
        let pw2 = pw.clone();
        let h = tokio::spawn(async move {
            b2.authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[pw2],
            )
            .await
        });

        let req_id = loop {
            let pending = broker.pending_requests();
            if let Some(req) = pending.first() {
                let SecretRequestKind::Approval(info) = &req.request else {
                    panic!("expected approval");
                };
                assert_eq!(info.items[0].origin_match, OriginMatch::Matches);
                assert_eq!(info.items[0].username.as_deref(), Some("alice@example.com"));
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };

        broker
            .resolve_request(
                &req_id,
                ApprovalDecision::ApproveLease { ttl_secs: Some(1) },
            )
            .unwrap();
        let res = h.await.unwrap().unwrap();
        assert_eq!(*res[0].value, "gh_secret_pw");

        // Second resolve on same agent, origin, AND field uses lease without prompting!
        let res2 = broker
            .authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                std::slice::from_ref(&pw),
            )
            .await
            .unwrap();
        assert_eq!(*res2[0].value, "gh_secret_pw");

        // Different field (`totp`) on the same item still prompts because leases are per-field.
        let b_totp = broker.clone();
        let totp_clone = totp.clone();
        let totp_task = tokio::spawn(async move {
            b_totp
                .authorize_and_resolve(
                    "root",
                    SecretTarget::Browser {
                        origin: "https://github.com".into(),
                        tls_verified: true,
                    },
                    &[totp_clone],
                )
                .await
        });
        let totp_req_id = loop {
            let pending = broker.pending_requests();
            if let Some(req) = pending.first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&totp_req_id, ApprovalDecision::ApproveOnce)
            .unwrap();
        let res_totp = totp_task.await.unwrap().unwrap();
        assert_eq!(*res_totp[0].value, "424242");

        // Different origin does NOT hit the lease and prompts with OriginMatch::Mismatch!
        let b3 = broker.clone();
        let pw3 = pw.clone();
        let mismatch_task = tokio::spawn(async move {
            b3.authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://evil.example".into(),
                    tls_verified: true,
                },
                &[pw3],
            )
            .await
        });
        let mismatch_id = loop {
            let pending = broker.pending_requests();
            if let Some(req) = pending.first() {
                let SecretRequestKind::Approval(info) = &req.request else {
                    panic!("expected approval");
                };
                assert_eq!(info.items[0].origin_match, OriginMatch::Mismatch);
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&mismatch_id, ApprovalDecision::Deny { reason: None })
            .unwrap();
        assert!(mismatch_task.await.unwrap().is_err());

        // TLS guard rejects https:// with tls_verified: false before prompting.
        let tls_err = broker
            .authorize_and_resolve(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: false,
                },
                std::slice::from_ref(&pw),
            )
            .await
            .unwrap_err();
        assert!(tls_err.to_string().contains("ignore_https_errors"));

        // Revoke by handle reference drops the lease.
        assert_eq!(broker.state().await.active_leases.len(), 1);
        assert_eq!(broker.revoke_by_ref(Some(&pw)), 1);
        assert!(broker.state().await.active_leases.is_empty());

        // Re-grant short lease via default TTL and verify expiry.
        let resolver = broker.for_agent("child");
        let r_clone = resolver.clone();
        let pw4 = pw.clone();
        let h2 = tokio::spawn(async move {
            r_clone
                .authorize_and_resolve(
                    "",
                    SecretTarget::Tool {
                        name: "bash".into(),
                        summary: "curl".into(),
                    },
                    &[pw4],
                )
                .await
        });
        let req2 = loop {
            let pending = broker.pending_requests();
            if let Some(req) = pending.first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req2, ApprovalDecision::ApproveLease { ttl_secs: None })
            .unwrap();
        let _ = h2.await.unwrap().unwrap();
        assert_eq!(broker.state().await.active_leases.len(), 1);

        // Default TTL in this test is 80ms; verify expiry after ~100ms.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(broker.state().await.active_leases.is_empty());
    }

    #[tokio::test]
    async fn unlock_workflow_resolves_pending_unlock_request() {
        let vault = Arc::new(MemoryVault::locked("bw", "top-secret"));
        vault.insert_login("id1", "Site", ["https://site.test"], "u", "p", None);
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));

        let mut rx = broker.subscribe();
        let b2 = broker.clone();
        let unlock_waiter =
            tokio::spawn(async move { b2.request_unlock("root", "bw", "need site creds").await });

        loop {
            let state = broker.state().await;
            if let Some(req) = state.pending_requests.first() {
                assert!(matches!(req.request, SecretRequestKind::Unlock(_)));
                break;
            }
            rx.changed().await.unwrap();
        }

        // Wrong password leaves vault locked and returns error to UI.
        assert!(
            broker
                .unlock_vault("bw", Some(Zeroizing::new("wrong".into())))
                .await
                .is_err()
        );
        assert_eq!(broker.pending_requests().len(), 1);

        // Right password unlocks vault and resolves the pending unlock request.
        broker
            .unlock_vault("bw", Some(Zeroizing::new("top-secret".into())))
            .await
            .unwrap();
        unlock_waiter.await.unwrap().unwrap();
        assert!(broker.pending_requests().is_empty());
    }

    #[tokio::test]
    async fn strip_vault_env_removes_bw_session() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.env("BW_SESSION", "leak_me");
        strip_vault_env(&mut cmd);
        let out = cmd
            .args(["-c", "printf %s \"${BW_SESSION:-cleared}\""])
            .output()
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "cleared");
    }

    #[tokio::test]
    async fn lock_vault_clears_leases_and_revoke_lease_removes_by_id() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(300));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw = gh.fields["password"].clone();

        let mut rx = broker.subscribe();
        let b2 = broker.clone();
        let h = tokio::spawn(async move {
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

        let req_id = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req_id, ApprovalDecision::ApproveLease { ttl_secs: None })
            .unwrap();
        let _ = h.await.unwrap().unwrap();

        let leases = broker.state().await.active_leases;
        assert_eq!(leases.len(), 1);
        assert!(broker.revoke_lease(&leases[0].id));
        assert!(!broker.revoke_lease(&leases[0].id));
        assert!(broker.state().await.active_leases.is_empty());

        // Re-grant lease then lock vault -> leases must be cleared.
        let pw2 = gh.fields["password"].clone();
        let b3 = broker.clone();
        let h2 = tokio::spawn(async move {
            b3.authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "curl".into(),
                },
                &[pw2],
            )
            .await
        });
        let req2 = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req2, ApprovalDecision::ApproveLease { ttl_secs: None })
            .unwrap();
        let _ = h2.await.unwrap().unwrap();
        assert_eq!(broker.state().await.active_leases.len(), 1);

        broker.sync_vault("bw").await.unwrap();
        assert_eq!(broker.state().await.active_leases.len(), 1);

        broker.lock_vault("bw").await.unwrap();
        assert!(broker.state().await.active_leases.is_empty());
    }

    #[tokio::test]
    async fn per_field_lease_merges_fields_and_two_phase_browser_auth_works() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(300));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let user = gh.fields["username"].clone();
        let pw = gh.fields["password"].clone();
        let resolver = broker.for_agent("root");

        // 1. Grant lease on `username` only.
        let mut rx = broker.subscribe();
        let r1 = resolver.clone();
        let u1 = user.clone();
        let t1 = tokio::spawn(async move {
            r1.authorize(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[u1],
            )
            .await
        });
        let req1 = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req1, ApprovalDecision::ApproveLease { ttl_secs: Some(60) })
            .unwrap();
        let auth1 = t1.await.unwrap().unwrap();
        let resolved1 = resolver.resolve_authorized(&auth1).await.unwrap();
        assert_eq!(*resolved1[0].value, "alice@example.com");

        let leases = broker.state().await.active_leases;
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].fields, vec!["username"]);

        // 2. Requesting `password` must STILL prompt because only `username` is leased!
        let r2 = resolver.clone();
        let p2 = pw.clone();
        let t2 = tokio::spawn(async move {
            r2.authorize(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[p2],
            )
            .await
        });
        let req2 = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req2, ApprovalDecision::ApproveLease { ttl_secs: Some(60) })
            .unwrap();
        let auth2 = t2.await.unwrap().unwrap();
        let resolved2 = resolver.resolve_authorized(&auth2).await.unwrap();
        assert_eq!(*resolved2[0].value, "gh_secret_pw");

        // Lease merged both fields (sorted) rather than duplicating.
        let leases = broker.state().await.active_leases;
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].fields, vec!["password", "username"]);

        // 3. Requesting both `username` and `password` hits the merged lease without prompting.
        let auth3 = resolver
            .authorize(
                "root",
                SecretTarget::Browser {
                    origin: "https://github.com".into(),
                    tls_verified: true,
                },
                &[user, pw],
            )
            .await
            .unwrap();
        let resolved3 = resolver.resolve_authorized(&auth3).await.unwrap();
        assert_eq!(resolved3.len(), 2);
        assert_eq!(*resolved3[0].value, "alice@example.com");
        assert_eq!(*resolved3[1].value, "gh_secret_pw");
    }

    #[tokio::test]
    async fn unbounded_lease_ttl_is_clamped_without_overflow_panic() {
        let (_, broker) = make_hub_and_broker(Duration::from_secs(u64::MAX));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let gh = listed.items.iter().find(|i| i.name == "GitHub").unwrap();
        let pw = gh.fields["password"].clone();

        let mut rx = broker.subscribe();
        let b2 = broker.clone();
        let pw2 = pw.clone();
        let task = tokio::spawn(async move {
            b2.authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "curl".into(),
                },
                &[pw2],
            )
            .await
        });

        let req_id = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };

        broker
            .resolve_request(
                &req_id,
                ApprovalDecision::ApproveLease {
                    ttl_secs: Some(u64::MAX),
                },
            )
            .unwrap();
        let resolved = task.await.unwrap().unwrap();
        assert_eq!(*resolved[0].value, "gh_secret_pw");

        let leases = broker.state().await.active_leases;
        assert_eq!(leases.len(), 1);
        assert!(leases[0].expires_in_secs <= MAX_LEASE_TTL_SECS);
    }
}
