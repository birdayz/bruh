use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

/// How usernames may appear during unattended `secrets.list` discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExposeUsernames {
    /// Withhold usernames from unattended `list`; expose only the injectable `"username"` field.
    #[default]
    False,
    /// Show a redacted hint such as `a***@example.com`.
    Masked,
    /// Include plaintext usernames in `list` metadata.
    True,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Login,
    Card,
    Identity,
    Note,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Username,
    Password,
    Totp,
    HiddenText,
    Text,
    Notes,
    CardNumber,
    CardExpMonth,
    CardExpYear,
    CardCode,
    CardHolder,
}

impl FieldKind {
    /// Whether the field must be treated as sensitive by output leak guards
    /// and DOM redaction.
    pub fn is_sensitive(self) -> bool {
        !matches!(self, Self::Username | Self::Text | Self::CardHolder)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDescriptor {
    /// Safe handle-addressable field key (`[A-Za-z0-9_.:-]+`), e.g. `"password"`
    /// or `"field.api_key"`.
    pub key: String,
    /// Human-readable label shown in UIs and `list` metadata.
    pub label: String,
    pub kind: FieldKind,
    pub sensitive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultItemSummary {
    pub vault: String,
    /// Provider-native item identifier (e.g. Bitwarden item UUID).
    pub id: String,
    pub name: String,
    pub kind: ItemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Sanitized origins/hosts extracted from item URIs (no query, fragment, or userinfo).
    pub hosts: Vec<String>,
    /// Optional username preview when configured via `expose_usernames`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username_hint: Option<String>,
    pub fields: Vec<FieldDescriptor>,
}

/// Metadata shown ONLY to the human inside an approval prompt (never returned to LLM).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalItemView {
    pub vault: String,
    pub id: String,
    pub name: String,
    pub kind: ItemKind,
    pub folder: Option<String>,
    /// Shown to the human for account disambiguation (e.g. `alice@work.com`).
    pub username: Option<String>,
    pub hosts: Vec<String>,
    pub fields: Vec<FieldDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VaultStatus {
    Unlocked,
    Locked {
        reason: String,
        can_unlock_interactive: bool,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecondFactorProvider {
    Authenticator,
    Email,
    Duo,
    YubiKey,
    WebAuthn,
    EmailNewDevice,
    Other(u8),
}

impl SecondFactorProvider {
    pub fn from_bw_code(code: u8) -> Self {
        match code {
            0 => Self::Authenticator,
            1 => Self::Email,
            2 => Self::Duo,
            3 => Self::YubiKey,
            7 => Self::WebAuthn,
            other => Self::Other(other),
        }
    }

    pub fn bw_code(self) -> Option<u8> {
        match self {
            Self::Authenticator => Some(0),
            Self::Email => Some(1),
            Self::Duo => Some(2),
            Self::YubiKey => Some(3),
            Self::WebAuthn => Some(7),
            Self::EmailNewDevice => None,
            Self::Other(code) => Some(code),
        }
    }
}

/// Pending second-factor challenge exposed while a vault remains locked
/// between credential submission and second-factor completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondFactorChallenge {
    pub providers: Vec<SecondFactorProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub query: Option<String>,
    pub origin: Option<String>,
    pub kind: Option<ItemKind>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginMatch {
    Matches,
    Mismatch,
    NoSavedUris,
    InsecureHttp,
    ExternalTool,
}

#[async_trait]
pub trait VaultProvider: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> &'static str;

    async fn status(&self) -> Result<VaultStatus>;
    async fn unlock(&self, credential: Option<Zeroizing<String>>) -> Result<()>;
    async fn lock(&self) -> Result<()>;
    async fn sync(&self) -> Result<()>;

    /// When the items `list` serves were last fetched from the backend, for a
    /// vault that caches them and can therefore go stale. `None` when the
    /// vault is locked or always current; such a vault is never auto-synced.
    async fn synced_at(&self) -> Option<Instant> {
        None
    }

    /// Pending second-factor challenge if the vault is currently awaiting a
    /// second factor to complete an unlock.
    async fn second_factor_challenge(&self) -> Option<SecondFactorChallenge> {
        None
    }

    /// Optional non-fatal diagnostic message for the vault's current state
    /// (e.g., items skipped during sync because they could not be decrypted).
    async fn diagnostic(&self) -> Option<String> {
        None
    }

    /// Submit a second-factor verification code to complete a pending unlock.
    async fn submit_second_factor(
        &self,
        _provider: SecondFactorProvider,
        _code: Zeroizing<String>,
    ) -> Result<()> {
        bail!(
            "second-factor authentication is not supported by `{}`",
            self.id()
        )
    }

    /// Request an email verification code for a pending second-factor challenge.
    async fn request_second_factor_email(&self) -> Result<()> {
        bail!(
            "email second-factor requests are not supported by `{}`",
            self.id()
        )
    }

    /// Unattended discovery: metadata only, never secret values.
    async fn list(&self, filter: &ListFilter) -> Result<Vec<VaultItemSummary>>;

    /// Human-only item details for the approval prompt.
    async fn inspect_for_approval(&self, id: &str) -> Result<ApprovalItemView>;

    /// Resolve a field value right at injection time. TOTP codes are computed fresh.
    async fn resolve_field(&self, id: &str, field_key: &str) -> Result<Zeroizing<String>>;
}

/// Strip userinfo, path secrets, query strings, and fragments from a URI,
/// returning a canonical `scheme://host[:port]` or bare host string.
pub fn sanitize_host_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = Url::parse(trimmed)
        && let Some(host) = parsed.host_str()
    {
        let scheme = parsed.scheme().to_ascii_lowercase();
        if scheme == "http" || scheme == "https" {
            return Some(match parsed.port() {
                Some(port) => format!("{scheme}://{host}:{port}"),
                None => format!("{scheme}://{host}"),
            });
        }
        return Some(host.to_ascii_lowercase());
    }
    // Bare hostname or `host/path`: keep only host[:port].
    let without_scheme = trimmed.split("://").nth(1).unwrap_or(trimmed);
    let authority = without_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?.trim();
    if host_port.is_empty() {
        None
    } else {
        Some(host_port.to_ascii_lowercase())
    }
}

pub fn sanitize_hosts<'a>(uris: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in uris {
        if let Some(clean) = sanitize_host_uri(raw)
            && !out.contains(&clean)
        {
            out.push(clean);
        }
    }
    out
}

pub fn mask_username(username: &str) -> String {
    let trimmed = username.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((local, domain)) = trimmed.split_once('@') {
        let first = local.chars().next().unwrap_or('*');
        let dom_first = domain.chars().next().unwrap_or('*');
        let tld = domain.rsplit('.').next().unwrap_or("");
        if domain.contains('.') && !tld.is_empty() {
            return format!("{first}***@{dom_first}***.{tld}");
        }
        return format!("{first}***@{dom_first}***");
    }
    let first = trimmed.chars().next().unwrap_or('*');
    format!("{first}***")
}

/// Compare a live browser origin against an item's saved hosts/URIs.
pub fn check_origin_match(
    target_origin: &str,
    saved_hosts: &[String],
) -> (OriginMatch, Vec<String>) {
    let mut warnings = Vec::new();
    let parsed_target = Url::parse(target_origin).ok();
    let target_host = parsed_target
        .as_ref()
        .and_then(|u| u.host_str())
        .map(str::to_ascii_lowercase);
    let is_insecure_http = parsed_target.as_ref().is_some_and(|u| {
        u.scheme().eq_ignore_ascii_case("http")
            && !matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    });
    if is_insecure_http {
        warnings.push("Target page uses unencrypted HTTP.".to_string());
    }
    if saved_hosts.is_empty() {
        warnings.push("This item has no saved URLs; verify the target site carefully.".to_string());
        return (
            if is_insecure_http {
                OriginMatch::InsecureHttp
            } else {
                OriginMatch::NoSavedUris
            },
            warnings,
        );
    }
    let Some(target_host) = target_host else {
        warnings.push(format!("Could not parse target origin `{target_origin}`."));
        return (OriginMatch::Mismatch, warnings);
    };
    let matches = saved_hosts.iter().any(|saved| {
        let saved_host = Url::parse(saved)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_else(|| {
                saved
                    .split(':')
                    .next()
                    .unwrap_or(saved)
                    .to_ascii_lowercase()
            });
        target_host == saved_host
            || target_host.ends_with(&format!(".{saved_host}"))
            || saved_host.ends_with(&format!(".{target_host}"))
    });
    if !matches {
        warnings.push(format!(
            "Requested origin `{target_origin}` does not match saved hosts ({}).",
            saved_hosts.join(", ")
        ));
        return (OriginMatch::Mismatch, warnings);
    }
    (
        if is_insecure_http {
            OriginMatch::InsecureHttp
        } else {
            OriginMatch::Matches
        },
        warnings,
    )
}

pub fn matches_filter(item: &VaultItemSummary, filter: &ListFilter) -> bool {
    if let Some(kind) = filter.kind
        && item.kind != kind
    {
        return false;
    }
    if let Some(origin) = filter
        .origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (status, _) = check_origin_match(origin, &item.hosts);
        if !matches!(status, OriginMatch::Matches | OriginMatch::InsecureHttp) {
            return false;
        }
    }
    if let Some(query) = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let q = query.to_ascii_lowercase();
        let in_name = item.name.to_ascii_lowercase().contains(&q);
        let in_folder = item
            .folder
            .as_deref()
            .is_some_and(|f| f.to_ascii_lowercase().contains(&q));
        let in_hosts = item
            .hosts
            .iter()
            .any(|h| h.to_ascii_lowercase().contains(&q));
        if !(in_name || in_folder || in_hosts) {
            return false;
        }
    }
    true
}

/// Convert an arbitrary custom field label into a safe handle key segment.
pub fn custom_field_key(index: usize, label: &str) -> String {
    let mut slug = String::new();
    let mut prev_underscore = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !slug.is_empty() {
            slug.push('_');
            prev_underscore = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_end_matches('_');
    if slug.is_empty() {
        format!("field.{index}")
    } else {
        format!("field.{index}.{slug}")
    }
}

/// In-memory vault implementation for tests and scripted fixtures.
#[derive(Clone, Default)]
pub struct MemoryVault {
    id: String,
    inner: Arc<Mutex<MemoryVaultState>>,
}

#[derive(Default)]
struct MemoryVaultState {
    unlocked: bool,
    master_password: Option<String>,
    expose_usernames: ExposeUsernames,
    items: BTreeMap<String, MemoryItem>,
}

#[derive(Clone)]
pub struct MemoryItem {
    pub id: String,
    pub name: String,
    pub kind: ItemKind,
    pub folder: Option<String>,
    pub hosts: Vec<String>,
    pub username: Option<String>,
    pub values: HashMap<String, String>,
    pub fields: Vec<FieldDescriptor>,
}

impl MemoryVault {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            inner: Arc::new(Mutex::new(MemoryVaultState {
                unlocked: true,
                master_password: None,
                expose_usernames: ExposeUsernames::False,
                items: BTreeMap::new(),
            })),
        }
    }

    pub fn locked(id: impl Into<String>, master_password: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            inner: Arc::new(Mutex::new(MemoryVaultState {
                unlocked: false,
                master_password: Some(master_password.into()),
                expose_usernames: ExposeUsernames::False,
                items: BTreeMap::new(),
            })),
        }
    }

    pub fn with_expose_usernames(self, expose: ExposeUsernames) -> Self {
        self.inner.lock().unwrap().expose_usernames = expose;
        self
    }

    pub fn insert_login(
        &self,
        id: impl Into<String>,
        name: impl Into<String>,
        hosts: impl IntoIterator<Item = &'static str>,
        username: impl Into<String>,
        password: impl Into<String>,
        totp: Option<&str>,
    ) {
        let id = id.into();
        let name = name.into();
        let username = username.into();
        let password = password.into();
        let mut values = HashMap::new();
        let mut fields = Vec::new();
        if !username.is_empty() {
            values.insert("username".into(), username.clone());
            fields.push(FieldDescriptor {
                key: "username".into(),
                label: "username".into(),
                kind: FieldKind::Username,
                sensitive: false,
            });
        }
        if !password.is_empty() {
            values.insert("password".into(), password);
            fields.push(FieldDescriptor {
                key: "password".into(),
                label: "password".into(),
                kind: FieldKind::Password,
                sensitive: true,
            });
        }
        if let Some(code) = totp {
            values.insert("totp".into(), code.to_string());
            fields.push(FieldDescriptor {
                key: "totp".into(),
                label: "totp".into(),
                kind: FieldKind::Totp,
                sensitive: true,
            });
        }
        let item = MemoryItem {
            id: id.clone(),
            name,
            kind: ItemKind::Login,
            folder: None,
            hosts: sanitize_hosts(hosts),
            username: (!username.is_empty()).then_some(username),
            values,
            fields,
        };
        self.inner.lock().unwrap().items.insert(id, item);
    }

    pub fn insert_item(&self, item: MemoryItem) {
        self.inner
            .lock()
            .unwrap()
            .items
            .insert(item.id.clone(), item);
    }
}

#[async_trait]
impl VaultProvider for MemoryVault {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "memory"
    }

    async fn status(&self) -> Result<VaultStatus> {
        let state = self.inner.lock().unwrap();
        Ok(if state.unlocked {
            VaultStatus::Unlocked
        } else {
            VaultStatus::Locked {
                reason: format!("vault `{}` is locked", self.id),
                can_unlock_interactive: true,
            }
        })
    }

    async fn unlock(&self, credential: Option<Zeroizing<String>>) -> Result<()> {
        let mut state = self.inner.lock().unwrap();
        match (&state.master_password, credential) {
            (Some(expected), Some(given)) if expected == &*given => {
                state.unlocked = true;
                Ok(())
            }
            (Some(_), Some(_)) => bail!("invalid master password"),
            (Some(_), None) => bail!("master password is required to unlock `{}`", self.id),
            (None, _) => {
                state.unlocked = true;
                Ok(())
            }
        }
    }

    async fn lock(&self) -> Result<()> {
        self.inner.lock().unwrap().unlocked = false;
        Ok(())
    }

    async fn sync(&self) -> Result<()> {
        if !self.inner.lock().unwrap().unlocked {
            bail!("vault `{}` is locked", self.id);
        }
        Ok(())
    }

    async fn list(&self, filter: &ListFilter) -> Result<Vec<VaultItemSummary>> {
        let state = self.inner.lock().unwrap();
        if !state.unlocked {
            bail!("vault `{}` is locked", self.id);
        }
        let limit = filter.limit.unwrap_or(50).min(200);
        let mut out = Vec::new();
        for item in state.items.values() {
            let username_hint = match state.expose_usernames {
                ExposeUsernames::False => None,
                ExposeUsernames::Masked => item.username.as_deref().map(mask_username),
                ExposeUsernames::True => item.username.clone(),
            };
            let summary = VaultItemSummary {
                vault: self.id.clone(),
                id: item.id.clone(),
                name: item.name.clone(),
                kind: item.kind,
                folder: item.folder.clone(),
                hosts: item.hosts.clone(),
                username_hint,
                fields: item.fields.clone(),
            };
            if matches_filter(&summary, filter) {
                out.push(summary);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    async fn inspect_for_approval(&self, id: &str) -> Result<ApprovalItemView> {
        let state = self.inner.lock().unwrap();
        if !state.unlocked {
            bail!("vault `{}` is locked", self.id);
        }
        let item = state
            .items
            .get(id)
            .ok_or_else(|| anyhow!("secret item `{id}` not found in vault `{}`", self.id))?;
        Ok(ApprovalItemView {
            vault: self.id.clone(),
            id: item.id.clone(),
            name: item.name.clone(),
            kind: item.kind,
            folder: item.folder.clone(),
            username: item.username.clone(),
            hosts: item.hosts.clone(),
            fields: item.fields.clone(),
        })
    }

    async fn resolve_field(&self, id: &str, field_key: &str) -> Result<Zeroizing<String>> {
        let state = self.inner.lock().unwrap();
        if !state.unlocked {
            bail!("vault `{}` is locked", self.id);
        }
        let item = state
            .items
            .get(id)
            .with_context(|| format!("secret item `{id}` not found"))?;
        let val = item
            .values
            .get(field_key)
            .with_context(|| format!("field `{field_key}` not present on `{}`", item.name))?;
        Ok(Zeroizing::new(val.clone()))
    }
}
