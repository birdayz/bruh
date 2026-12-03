//! Native Bitwarden server API `VaultProvider` implementation.
//!
//! Supports self-hosted Bitwarden / Vaultwarden instances without spawning
//! `bw` or `rbw` subprocesses. The hosted Bitwarden Cloud is refused; see
//! [`api::hosted_cloud`].

pub mod api;
pub mod cipher;
pub mod crypto;
pub mod totp;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use rsa::RsaPrivateKey;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::vault::{
    ApprovalItemView, ExposeUsernames, ListFilter, SecondFactorChallenge, SecondFactorProvider,
    VaultItemSummary, VaultProvider, VaultStatus, mask_username, matches_filter,
};

use api::{
    BitwardenApiClient, RefreshOutcome, SecondFactorSubmission, SyncOutcome, SyncResponse,
    TokenOutcome, TokenSuccess,
};
use cipher::{StoredCipher, parse_sync_cipher, resolve_cipher_field};
use crypto::{
    SymmetricKey, decrypt_bytes, decrypt_string, decrypt_symmetric_key, derive_master_key,
    derive_master_password_hash, normalize_email, parse_rsa_private_key, stretch_master_key,
};

const PENDING_LOGIN_TTL: Duration = Duration::from_secs(300);
const TOKEN_REFRESH_LEEWAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct BitwardenConfig {
    pub server: String,
    pub email: String,
    pub expose_usernames: ExposeUsernames,
    pub device_id_path: Option<PathBuf>,
}

struct PendingLogin {
    email_norm: String,
    master_key: Zeroizing<[u8; 32]>,
    master_password_hash: Zeroizing<String>,
    challenge: SecondFactorChallenge,
    expires_at: Instant,
}

impl Drop for PendingLogin {
    fn drop(&mut self) {
        self.master_key.zeroize();
        self.master_password_hash.zeroize();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SyncSkipped {
    orgs: usize,
    ciphers: usize,
}

struct UnlockedSession {
    access_token: Zeroizing<String>,
    refresh_token: Option<Zeroizing<String>>,
    expires_at: Option<Instant>,
    user_key: Zeroizing<SymmetricKey>,
    private_key: Option<RsaPrivateKey>,
    org_keys: HashMap<String, SymmetricKey>,
    ciphers: BTreeMap<String, StoredCipher>,
    skipped: SyncSkipped,
    /// When `ciphers` was last fetched from `/sync`.
    synced_at: Instant,
}

impl Drop for UnlockedSession {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(rt) = &mut self.refresh_token {
            rt.zeroize();
        }
        Zeroize::zeroize(&mut *self.user_key);
        for key in self.org_keys.values_mut() {
            key.zeroize();
        }
        self.org_keys.clear();
        self.ciphers.clear();
    }
}

#[derive(Default)]
struct VaultMemory {
    session: Option<UnlockedSession>,
    pending_login: Option<PendingLogin>,
}

impl VaultMemory {
    fn prune_expired_pending(&mut self) {
        if let Some(pending) = &self.pending_login
            && Instant::now() >= pending.expires_at
        {
            self.pending_login = None;
        }
    }

    fn clear_all(&mut self) {
        self.session = None;
        self.pending_login = None;
    }
}

/// Native Bitwarden server API vault provider.
pub struct BitwardenVault {
    id: String,
    config: BitwardenConfig,
    api: Result<BitwardenApiClient, String>,
    op_lock: tokio::sync::Mutex<()>,
    mem: Mutex<VaultMemory>,
}

impl Drop for BitwardenVault {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.mem.lock() {
            guard.clear_all();
        }
    }
}

impl BitwardenVault {
    pub fn new(id: impl Into<String>, config: BitwardenConfig) -> Self {
        let api = BitwardenApiClient::new(&config.server).map_err(|e| e.to_string());
        Self {
            id: id.into(),
            config,
            api,
            op_lock: tokio::sync::Mutex::new(()),
            mem: Mutex::new(VaultMemory::default()),
        }
    }

    fn client(&self) -> Result<&BitwardenApiClient> {
        self.api
            .as_ref()
            .map_err(|msg| anyhow!("vault `{}` misconfigured: {msg}", self.id))
    }

    fn device_id_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.config.device_id_path {
            return Ok(path.clone());
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
            .ok_or_else(|| anyhow!("HOME is not set for Bitwarden device identifier storage"))?;
        Ok(PathBuf::from(home)
            .join(".bruh")
            .join("secrets")
            .join(format!("{}.device-id", self.id)))
    }

    fn load_or_create_device_id(&self) -> Result<String> {
        let path = self.device_id_path()?;
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if Uuid::parse_str(trimmed).is_ok() {
                return Ok(trimmed.to_string());
            }
        }
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("device identifier path has no parent"))?;
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create secrets state directory {}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }

        let id = Uuid::new_v4().to_string();
        std::fs::write(&path, format!("{id}\n")).with_context(|| {
            format!(
                "failed to persist Bitwarden device identifier {}",
                path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(id)
    }

    /// Return `(skipped_orgs, skipped_ciphers)` from the most recent sync.
    pub fn skipped_counts(&self) -> (usize, usize) {
        self.mem
            .lock()
            .unwrap()
            .session
            .as_ref()
            .map(|s| (s.skipped.orgs, s.skipped.ciphers))
            .unwrap_or((0, 0))
    }

    async fn complete_login(&self, token: TokenSuccess, master_key: &[u8; 32]) -> Result<()> {
        let client = self.client()?;
        let stretched = stretch_master_key(master_key)?;

        let SyncOutcome::Ok(sync_resp) = client.sync(&token.access_token).await? else {
            bail!("Bitwarden sync failed with unauthorized token right after login");
        };

        let enc_user_key = token
            .key
            .as_deref()
            .or_else(|| sync_resp.profile.as_ref().and_then(|p| p.key.as_deref()))
            .ok_or_else(|| anyhow!("Bitwarden login response missing user key"))?;
        let user_key = decrypt_symmetric_key(enc_user_key, Some(&stretched), None)?;

        let enc_priv_key = token.private_key.as_deref().or_else(|| {
            sync_resp
                .profile
                .as_ref()
                .and_then(|p| p.private_key.as_deref())
        });
        let private_key = match enc_priv_key.filter(|s| !s.trim().is_empty()) {
            Some(enc_pk) => {
                let pk_der = decrypt_bytes(enc_pk, Some(&user_key), None)?;
                Some(parse_rsa_private_key(&pk_der)?)
            }
            None => None,
        };

        let (org_keys, ciphers, skipped) =
            decrypt_sync_vault(&sync_resp, &user_key, private_key.as_ref());

        let expires_at = token_expires_at(token.expires_in_secs);

        let mut mem = self.mem.lock().unwrap();
        mem.pending_login = None;
        mem.session = Some(UnlockedSession {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            expires_at,
            user_key,
            private_key,
            org_keys,
            ciphers,
            skipped,
            synced_at: Instant::now(),
        });
        Ok(())
    }
}

fn token_expires_at(expires_in_secs: u64) -> Option<Instant> {
    if expires_in_secs == 0 {
        return None;
    }
    Instant::now().checked_add(Duration::from_secs(expires_in_secs))
}

fn decrypt_sync_vault(
    sync_resp: &SyncResponse,
    user_key: &SymmetricKey,
    private_key: Option<&RsaPrivateKey>,
) -> (
    HashMap<String, SymmetricKey>,
    BTreeMap<String, StoredCipher>,
    SyncSkipped,
) {
    let mut skipped = SyncSkipped::default();
    let mut org_keys = HashMap::new();
    if let Some(profile) = &sync_resp.profile {
        for org in &profile.organizations {
            if !org.enabled {
                continue;
            }
            let Some(enc_org_key) = org.key.as_deref().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let Some(priv_key) = private_key else {
                skipped.orgs += 1;
                continue;
            };
            match decrypt_symmetric_key(enc_org_key, None, Some(priv_key)) {
                Ok(org_key) => {
                    org_keys.insert(org.id.clone(), (*org_key).clone());
                }
                Err(_) => {
                    skipped.orgs += 1;
                }
            }
        }
    }

    let mut folders = HashMap::new();
    for folder in &sync_resp.folders {
        if let Some(enc_name) = folder.name.as_deref().filter(|s| !s.trim().is_empty())
            && let Ok(name) = decrypt_string(enc_name, user_key)
        {
            folders.insert(folder.id.clone(), name.trim().to_string());
        }
    }

    let mut ciphers = BTreeMap::new();
    for cipher in sync_resp.ciphers.iter().cloned() {
        match parse_sync_cipher(cipher, &folders, user_key, &org_keys) {
            Ok(Some(stored)) => {
                ciphers.insert(stored.meta.id.clone(), stored);
            }
            Ok(None) => {}
            Err(_) => {
                skipped.ciphers += 1;
            }
        }
    }

    (org_keys, ciphers, skipped)
}

#[async_trait]
impl VaultProvider for BitwardenVault {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "bitwarden"
    }

    async fn status(&self) -> Result<VaultStatus> {
        if let Err(msg) = &self.api {
            return Ok(VaultStatus::Unavailable {
                reason: msg.clone(),
            });
        }
        if self.config.email.trim().is_empty() {
            return Ok(VaultStatus::Unavailable {
                reason: format!("vault `{}` is missing email configuration", self.id),
            });
        }
        let mut mem = self.mem.lock().unwrap();
        mem.prune_expired_pending();
        if mem.session.is_some() {
            return Ok(VaultStatus::Unlocked);
        }
        if mem.pending_login.is_some() {
            return Ok(VaultStatus::Locked {
                reason: format!("vault `{}` requires second-factor verification", self.id),
                can_unlock_interactive: true,
            });
        }
        Ok(VaultStatus::Locked {
            reason: format!("vault `{}` is locked", self.id),
            can_unlock_interactive: true,
        })
    }

    async fn synced_at(&self) -> Option<Instant> {
        self.mem
            .lock()
            .unwrap()
            .session
            .as_ref()
            .map(|s| s.synced_at)
    }

    async fn second_factor_challenge(&self) -> Option<SecondFactorChallenge> {
        let mut mem = self.mem.lock().unwrap();
        mem.prune_expired_pending();
        mem.pending_login.as_ref().map(|p| p.challenge.clone())
    }

    async fn diagnostic(&self) -> Option<String> {
        let mem = self.mem.lock().unwrap();
        let skipped = mem.session.as_ref()?.skipped;
        match (skipped.orgs, skipped.ciphers) {
            (0, 0) => None,
            (orgs, 0) => Some(format!("skipped {orgs} undecryptable organization key(s)")),
            (0, ciphers) => Some(format!("skipped {ciphers} undecryptable vault item(s)")),
            (orgs, ciphers) => Some(format!(
                "skipped {orgs} undecryptable organization key(s) and {ciphers} undecryptable vault item(s)"
            )),
        }
    }

    async fn unlock(&self, credential: Option<Zeroizing<String>>) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let client = self.client()?;
        let email_norm = normalize_email(&self.config.email);
        if email_norm.is_empty() {
            bail!("Bitwarden vault `{}` email is empty", self.id);
        }

        let password = credential
            .ok_or_else(|| anyhow!("master password is required to unlock `{}`", self.id))?;
        if password.is_empty() {
            bail!("master password must not be empty");
        }

        let kdf = client.prelogin(&email_norm).await?;
        let email_for_kdf = email_norm.clone();
        let (master_key, master_password_hash) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let mk = derive_master_key(&password, &email_for_kdf, kdf)?;
                let hash = derive_master_password_hash(&mk, &password);
                drop(password);
                Ok((mk, hash))
            })
            .await
            .map_err(|_| anyhow!("key derivation task aborted"))??;

        let device_id = self.load_or_create_device_id()?;
        match client
            .login_password(
                &email_norm,
                &master_password_hash,
                &device_id,
                SecondFactorSubmission::None,
            )
            .await?
        {
            TokenOutcome::Success(token) => self.complete_login(token, &master_key).await,
            TokenOutcome::SecondFactor(challenge) => {
                let mut mem = self.mem.lock().unwrap();
                mem.session = None;
                mem.pending_login = Some(PendingLogin {
                    email_norm,
                    master_key,
                    master_password_hash,
                    challenge,
                    expires_at: Instant::now() + PENDING_LOGIN_TTL,
                });
                Ok(())
            }
        }
    }

    async fn submit_second_factor(
        &self,
        provider: SecondFactorProvider,
        code: Zeroizing<String>,
    ) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let client = self.client()?;
        let (email_norm, master_key, master_password_hash) = {
            let mut mem = self.mem.lock().unwrap();
            mem.prune_expired_pending();
            let pending = mem.pending_login.as_ref().ok_or_else(|| {
                anyhow!(
                    "no active second-factor challenge for vault `{}`; unlock again",
                    self.id
                )
            })?;
            (
                pending.email_norm.clone(),
                pending.master_key.clone(),
                pending.master_password_hash.clone(),
            )
        };

        let trimmed_code = Zeroizing::new(code.trim().to_string());
        drop(code);
        if trimmed_code.is_empty() {
            bail!("second-factor code must not be empty");
        }

        let device_id = self.load_or_create_device_id()?;
        match client
            .login_password(
                &email_norm,
                &master_password_hash,
                &device_id,
                SecondFactorSubmission::Code {
                    provider,
                    code: &trimmed_code,
                },
            )
            .await?
        {
            TokenOutcome::Success(token) => self.complete_login(token, &master_key).await,
            TokenOutcome::SecondFactor(_) => {
                bail!("second-factor verification failed; check the code and try again")
            }
        }
    }

    async fn request_second_factor_email(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let client = self.client()?;
        let (email_norm, master_password_hash, is_new_device) = {
            let mut mem = self.mem.lock().unwrap();
            mem.prune_expired_pending();
            let pending = mem.pending_login.as_ref().ok_or_else(|| {
                anyhow!(
                    "no active second-factor challenge for vault `{}`; unlock again",
                    self.id
                )
            })?;
            let is_new_device = pending
                .challenge
                .providers
                .contains(&SecondFactorProvider::EmailNewDevice)
                && !pending
                    .challenge
                    .providers
                    .contains(&SecondFactorProvider::Email);
            (
                pending.email_norm.clone(),
                pending.master_password_hash.clone(),
                is_new_device,
            )
        };
        client
            .send_second_factor_email(&email_norm, &master_password_hash, is_new_device)
            .await
    }

    async fn lock(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        self.mem.lock().unwrap().clear_all();
        Ok(())
    }

    async fn sync(&self) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let client = self.client()?;

        let (mut access_token, mut refresh_token, needs_refresh) = {
            let mem = self.mem.lock().unwrap();
            let session = mem
                .session
                .as_ref()
                .ok_or_else(|| anyhow!("vault `{}` is locked", self.id))?;
            let needs_refresh = session
                .expires_at
                .is_some_and(|exp| Instant::now() + TOKEN_REFRESH_LEEWAY >= exp);
            (
                session.access_token.clone(),
                session.refresh_token.clone(),
                needs_refresh,
            )
        };

        let mut new_expires_at: Option<Instant> = None;
        if needs_refresh && let Some(rt) = refresh_token.as_deref() {
            match client.refresh_token(rt).await? {
                RefreshOutcome::Ok(refreshed) => {
                    access_token = refreshed.access_token;
                    if let Some(new_rt) = refreshed.refresh_token {
                        refresh_token = Some(new_rt);
                    }
                    new_expires_at = token_expires_at(refreshed.expires_in_secs);
                }
                RefreshOutcome::Rejected(err) => {
                    self.mem.lock().unwrap().clear_all();
                    return Err(err);
                }
            }
        }

        let sync_resp = match client.sync(&access_token).await? {
            SyncOutcome::Ok(resp) => resp,
            SyncOutcome::Unauthorized => {
                let Some(rt) = refresh_token.as_deref() else {
                    self.mem.lock().unwrap().clear_all();
                    bail!(
                        "Bitwarden session expired; unlock vault `{}` again",
                        self.id
                    );
                };
                let refreshed = match client.refresh_token(rt).await? {
                    RefreshOutcome::Ok(r) => r,
                    RefreshOutcome::Rejected(err) => {
                        self.mem.lock().unwrap().clear_all();
                        return Err(err);
                    }
                };
                access_token = refreshed.access_token;
                if let Some(new_rt) = refreshed.refresh_token {
                    refresh_token = Some(new_rt);
                }
                new_expires_at = token_expires_at(refreshed.expires_in_secs);
                match client.sync(&access_token).await? {
                    SyncOutcome::Ok(resp) => resp,
                    SyncOutcome::Unauthorized => {
                        self.mem.lock().unwrap().clear_all();
                        bail!("Bitwarden session unauthorized after refresh; unlock again");
                    }
                }
            }
        };

        let mut mem = self.mem.lock().unwrap();
        let Some(session) = mem.session.as_mut() else {
            bail!("vault `{}` was locked during sync", self.id);
        };
        let (org_keys, ciphers, skipped) =
            decrypt_sync_vault(&sync_resp, &session.user_key, session.private_key.as_ref());
        session.access_token = access_token;
        session.refresh_token = refresh_token;
        if let Some(exp) = new_expires_at {
            session.expires_at = Some(exp);
        }
        session.org_keys = org_keys;
        session.ciphers = ciphers;
        session.skipped = skipped;
        session.synced_at = Instant::now();
        Ok(())
    }

    async fn list(&self, filter: &ListFilter) -> Result<Vec<VaultItemSummary>> {
        let mem = self.mem.lock().unwrap();
        let session = mem
            .session
            .as_ref()
            .ok_or_else(|| anyhow!("vault `{}` is locked", self.id))?;
        let limit = filter.limit.unwrap_or(50).min(200);
        let mut out = Vec::new();
        for stored in session.ciphers.values() {
            let meta = &stored.meta;
            let username_hint = match self.config.expose_usernames {
                ExposeUsernames::False => None,
                ExposeUsernames::Masked => meta.username.as_deref().map(mask_username),
                ExposeUsernames::True => meta.username.clone(),
            };
            let summary = VaultItemSummary {
                vault: self.id.clone(),
                id: meta.id.clone(),
                name: meta.name.clone(),
                kind: meta.kind,
                folder: meta.folder.clone(),
                hosts: meta.hosts.clone(),
                username_hint,
                fields: meta.fields.clone(),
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
        let mem = self.mem.lock().unwrap();
        let session = mem
            .session
            .as_ref()
            .ok_or_else(|| anyhow!("vault `{}` is locked", self.id))?;
        let stored = session
            .ciphers
            .get(id)
            .ok_or_else(|| anyhow!("secret item `{id}` not found in vault `{}`", self.id))?;
        let meta = &stored.meta;
        Ok(ApprovalItemView {
            vault: self.id.clone(),
            id: meta.id.clone(),
            name: meta.name.clone(),
            kind: meta.kind,
            folder: meta.folder.clone(),
            username: meta.username.clone(),
            hosts: meta.hosts.clone(),
            fields: meta.fields.clone(),
        })
    }

    async fn resolve_field(&self, id: &str, field_key: &str) -> Result<Zeroizing<String>> {
        let mem = self.mem.lock().unwrap();
        let session = mem
            .session
            .as_ref()
            .ok_or_else(|| anyhow!("vault `{}` is locked", self.id))?;
        let stored = session
            .ciphers
            .get(id)
            .ok_or_else(|| anyhow!("secret item `{id}` not found in vault `{}`", self.id))?;
        resolve_cipher_field(stored, field_key, &session.user_key, &session.org_keys)
    }
}
