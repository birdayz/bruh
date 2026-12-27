//! Local cross-session admission. The journal remains exclusively owned by its agent.

use anyhow::{Context as _, Result, bail, ensure};
use async_trait::async_trait;
use bruh_core::messaging::{
    Acceptance, Envelope, Identity, Kind, Observer, Outcome, OutcomeStatus, Receipt, Recipient,
    Sender, SessionMessenger, Source,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use subtle::ConstantTimeEq as _;
use tokio_util::sync::CancellationToken;

use crate::proto::bruh::web::v1 as pb;

#[path = "session_messaging_rpc.rs"]
mod rpc;
#[cfg(test)]
#[path = "session_messaging_tests.rs"]
mod tests;

const ADMISSION_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_OUTCOME_TEXT_BYTES: usize = 256 * 1024;
const OUTCOME_TRUNCATION_MARKER: &str = "\n\n[session reply truncated to 256 KiB]";

async fn admission_rpc<T, E>(
    operation: &str,
    call: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    tokio::time::timeout(ADMISSION_RPC_TIMEOUT, call)
        .await
        .with_context(|| {
            format!(
                "session message {operation} timed out; admission is uncertain; no replay was attempted; inspect the request id"
            )
        })?
        .map_err(Into::into)
}

static ENDPOINTS: OnceLock<Mutex<HashMap<PathBuf, Weak<Endpoint>>>> = OnceLock::new();

fn endpoints() -> &'static Mutex<HashMap<PathBuf, Weak<Endpoint>>> {
    ENDPOINTS.get_or_init(Mutex::default)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerReadPhase {
    Before,
    After,
}

#[cfg(test)]
type OwnerReadHook = Arc<dyn Fn(OwnerReadPhase) + Send + Sync>;

#[cfg(test)]
type AuthorizationHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageStage {
    BeforeWrite,
    AfterRename,
    BeforeBarrier,
    LockWaiting,
}

#[cfg(test)]
type StorageHook = Arc<dyn Fn(StorageStage, &Path, Option<&Entry>) -> Result<()> + Send + Sync>;

#[cfg(test)]
type ChannelFactory = Arc<dyn Fn(&str, &Path) -> crate::socket::Channel + Send + Sync>;

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum ScopeAdmission {
    Waiting,
    Acquired,
    Returned,
}

/// Where persistence failures are reported: an embedded host's terminal
/// (RFC 0037), set by [`crate::Server::set_diagnostics`]; standard error
/// otherwise. One per process, as an embedded host is.
pub(crate) static DIAGNOSTICS: std::sync::OnceLock<crate::Diagnostics> = std::sync::OnceLock::new();

fn report(line: String) {
    match DIAGNOSTICS.get() {
        Some(sink) => sink(line),
        None => eprintln!("{line}"),
    }
}

#[derive(Clone)]
pub struct Directory {
    sessions: PathBuf,
    root: PathBuf,
    #[cfg(test)]
    owner_read_hook: Arc<Mutex<Option<OwnerReadHook>>>,
    #[cfg(test)]
    probe_peer_uid: Option<libc::uid_t>,
    #[cfg(test)]
    storage_hook: Arc<Mutex<Option<StorageHook>>>,
    #[cfg(test)]
    channel_factory: Arc<Mutex<Option<ChannelFactory>>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Owner {
    pub id: String,
    pub identity: Identity,
    pub socket: PathBuf,
    token: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Authorization {
    recipient: Identity,
    envelope: Envelope,
}

#[cfg(test)]
async fn pause_at(gate: &Mutex<Option<Arc<ReplyGate>>>) {
    let gate = gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct GrantLocation {
    socket: PathBuf,
    owner: Identity,
    agent: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    target: String,
    envelope: Envelope,
    receipt: Receipt,
    queued: bool,
    acceptance: Option<Acceptance>,
    outcome: Option<Outcome>,
    external_token: Option<String>,
    #[serde(default)]
    storage_failed: bool,
}

impl Entry {
    fn accepted_note(&self) -> bool {
        self.receipt.kind == Kind::Note && self.acceptance.is_some()
    }

    fn has_terminal_outcome(&self) -> bool {
        self.outcome.is_some() || self.accepted_note()
    }

    /// Note acceptance is itself terminal; accepted requests still owe an outcome.
    fn terminal_outcome(self) -> Option<Outcome> {
        if self.accepted_note() && self.outcome.is_none() {
            return Some(Outcome {
                receipt: self.receipt,
                status: OutcomeStatus::Completed,
                text: String::new(),
            });
        }
        self.outcome.map(public_outcome)
    }

    fn ensure_capacity(&self) -> Result<()> {
        let mut reserved = self.clone();
        reserved.queued = false;
        reserved.acceptance = Some(Acceptance {
            receipt: self.receipt.clone(),
            input_id: u64::MAX,
            record: u64::MAX,
        });
        reserved.outcome = Some(Outcome {
            receipt: self.receipt.clone(),
            status: OutcomeStatus::Interrupted,
            text: String::new(),
        });
        ensure!(
            serde_json::to_vec(&reserved)?.len() <= MAX_RECORD_BYTES - 6 * MAX_OUTCOME_TEXT_BYTES,
            "messaging envelope leaves insufficient space for a durable outcome"
        );
        Ok(())
    }
}

/// Legacy ledgers can contain private plugin diagnostics for notes, which
/// were previously not readable by senders. Never export their stored text.
fn public_outcome(mut outcome: Outcome) -> Outcome {
    if outcome.receipt.kind == Kind::Note {
        outcome.text = match outcome.status {
            OutcomeStatus::Completed => "",
            OutcomeStatus::Discarded => "The note was dropped before acceptance.",
            OutcomeStatus::Stopped => "The note was stopped before acceptance.",
            OutcomeStatus::Failed => "The note failed before acceptance.",
            OutcomeStatus::Interrupted => "The note may have been delivered. It will not be replayed.",
        }.into();
    }
    outcome
}

fn bounded_outcome(mut outcome: Outcome) -> Outcome {
    if outcome.text.len() > MAX_OUTCOME_TEXT_BYTES {
        let mut end = MAX_OUTCOME_TEXT_BYTES - OUTCOME_TRUNCATION_MARKER.len();
        while !outcome.text.is_char_boundary(end) {
            end -= 1;
        }
        outcome.text.truncate(end);
        outcome.text.push_str(OUTCOME_TRUNCATION_MARKER);
    }
    outcome
}

#[derive(Serialize, Deserialize)]
struct ExternalReceipt {
    token: String,
}

struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn identifier(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid messaging identifier"
    );
    Ok(())
}

fn sweep_stale_sockets(dir: &Path, keep: &Path, min_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let ours = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || path.extension().is_none_or(|ext| ext != "sock") {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_socket() || metadata.uid() != ours {
            continue;
        }
        if !min_age.is_zero()
            && metadata
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_none_or(|age| age < min_age)
        {
            continue;
        }
        if matches!(crate::socket::probe(&path), Ok(false)) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn secure_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "unsafe messaging file {}",
        path.display()
    );
    Ok(file)
}

fn open_record(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "unsafe messaging file"
    );
    ensure!(
        meta.len() <= MAX_RECORD_BYTES as u64,
        "messaging record exceeds storage limit"
    );
    Ok(file)
}

fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(open_record(path)?)?)
}

fn atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_with_sync(path, value, || Ok(()))
}

fn atomic_with_sync<T: Serialize>(
    path: &Path,
    value: &T,
    after_rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::io::Write as _;
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_RECORD_BYTES,
        "messaging record exceeds storage limit"
    );
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        after_rename()?;
        File::open(path.parent().expect("messaging record directory"))?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

impl Directory {
    pub fn new(sessions: impl Into<PathBuf>) -> Result<Self> {
        let sessions = sessions.into();
        ensure!(sessions.is_absolute(), "session directory must be absolute");
        std::fs::create_dir_all(&sessions)?;
        let sessions = sessions.canonicalize()?;
        let root = sessions.join(".messaging");
        crate::socket::prepare_socket_dir(&root.join("unused"))?;
        for name in ["owners", "ledger", "grants", "external"] {
            crate::socket::prepare_socket_dir(&root.join(name).join("unused"))?;
        }
        Ok(Self {
            sessions,
            root,
            #[cfg(test)]
            owner_read_hook: Arc::default(),
            #[cfg(test)]
            probe_peer_uid: None,
            #[cfg(test)]
            storage_hook: Arc::default(),
            #[cfg(test)]
            channel_factory: Arc::default(),
        })
    }

    fn target(&self, target: &str) -> Result<String> {
        let path = Path::new(target);
        let name = if path.is_absolute() {
            let parent = path.parent().context("session path has no parent")?;
            ensure!(
                parent.canonicalize()? == self.sessions,
                "target is outside the authorized session directory"
            );
            match std::fs::symlink_metadata(path) {
                Ok(metadata) => ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "session journal must be a regular file, not a symlink"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            path.file_name()
                .and_then(|name| name.to_str())
                .context("invalid session path")?
        } else {
            ensure!(path.components().count() == 1, "invalid session id");
            target
        };
        let id = name.strip_suffix(".jsonl").unwrap_or(name);
        identifier(id)?;
        Ok(id.to_owned())
    }

    fn journal_id(&self, path: &Path) -> Result<String> {
        ensure!(path.is_absolute(), "session path must be absolute");
        self.target(path.to_str().context("session path must be UTF-8")?)
    }

    fn path(&self, category: &str, id: &str, extension: &str) -> PathBuf {
        self.root.join(category).join(format!("{id}.{extension}"))
    }

    fn entry(&self, id: &str) -> Result<Entry> {
        identifier(id)?;
        read(&self.path("ledger", id, "json"))
    }

    fn transaction<T>(&self, id: &str, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        identifier(id)?;
        let path = self.path("ledger", id, "json");
        let lock = Lock(secure_file(&self.path("ledger", id, "lock"))?);
        #[cfg(not(test))]
        lock.0.lock()?;
        #[cfg(test)]
        match lock.0.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                self.observe_storage(StorageStage::LockWaiting, &path, None)?;
                lock.0.lock()?;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        work(&path)
    }

    #[cfg(test)]
    fn observe_storage(
        &self,
        stage: StorageStage,
        path: &Path,
        entry: Option<&Entry>,
    ) -> Result<()> {
        let hook = self.storage_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(stage, path, entry)?;
        }
        Ok(())
    }

    fn sync_record(&self, path: &Path, file: &File) -> Result<()> {
        #[cfg(test)]
        self.observe_storage(StorageStage::BeforeBarrier, path, None)?;
        file.sync_all()?;
        File::open(path.parent().context("messaging record has no directory")?)?.sync_all()?;
        Ok(())
    }

    fn synced_record<T: for<'de> Deserialize<'de>>(&self, path: &Path) -> Result<T> {
        let file = open_record(path)?;
        let value = serde_json::from_reader(&file)?;
        self.sync_record(path, &file)?;
        Ok(value)
    }

    fn checked_entry(&self, path: &Path, errors: Option<&Mutex<HashSet<String>>>) -> Result<Entry> {
        let id = path
            .file_stem()
            .and_then(|id| id.to_str())
            .context("invalid ledger request id")?;
        ensure!(
            !errors.is_some_and(|errors| errors.lock().unwrap().contains(id)),
            "durable session message storage failed; the outcome is uncertain"
        );
        let file = open_record(path)?;
        let mut entry: Entry = serde_json::from_reader(&file)?;
        ensure!(
            !entry.storage_failed,
            "durable session message storage failed; the outcome is uncertain"
        );
        if let Err(error) = self.sync_record(path, &file) {
            if errors.is_some() {
                self.mark_storage_failure(path, &mut entry, errors);
            }
            return Err(error);
        }
        Ok(entry)
    }

    fn store<T: Serialize>(&self, path: &Path, value: &T, _entry: Option<&Entry>) -> Result<()> {
        #[cfg(test)]
        self.observe_storage(StorageStage::BeforeWrite, path, _entry)?;
        atomic_with_sync(path, value, || {
            #[cfg(test)]
            self.observe_storage(StorageStage::AfterRename, path, _entry)?;
            Ok(())
        })
    }

    fn mark_storage_failure(
        &self,
        path: &Path,
        entry: &mut Entry,
        errors: Option<&Mutex<HashSet<String>>>,
    ) {
        if let Some(errors) = errors {
            errors
                .lock()
                .unwrap()
                .insert(entry.receipt.request_id.clone());
        }
        entry.storage_failed = true;
        if let Err(marking) = self.store(path, entry, Some(entry)) {
            report(format!(
                "session messaging: could not persist storage failure: {marking:#}"
            ));
        }
    }

    fn write_entry(
        &self,
        path: &Path,
        entry: &mut Entry,
        errors: Option<&Mutex<HashSet<String>>>,
    ) -> Result<()> {
        entry.storage_failed |=
            errors.is_some_and(|errors| errors.lock().unwrap().contains(&entry.receipt.request_id));
        if let Err(error) = self.store(path, entry, Some(entry)) {
            self.mark_storage_failure(path, entry, errors);
            return Err(error);
        }
        Ok(())
    }

    #[cfg(test)]
    fn observe_owner_read(&self, phase: OwnerReadPhase) {
        let hook = self.owner_read_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(phase);
        }
    }

    fn live_owner(&self, id: &str) -> Result<Option<Owner>> {
        identifier(id)?;
        #[cfg(test)]
        self.observe_owner_read(OwnerReadPhase::Before);
        let owner: Owner = match read(&self.path("owners", id, "json")) {
            Ok(owner) => owner,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        self.observe_owner_read(OwnerReadPhase::After);
        #[cfg(test)]
        if let Some(uid) = self.probe_peer_uid {
            return Ok(crate::socket::probe_with_uid(&owner.socket, uid)?.then_some(owner));
        }
        Ok(crate::socket::probe(&owner.socket)?.then_some(owner))
    }

    pub(crate) fn has_live_journal(&self, path: &Path) -> Result<bool> {
        let Ok(id) = self.journal_id(path) else {
            return Ok(false);
        };
        Ok(self.live_owner(&id)?.is_some())
    }

    pub fn owners(&self) -> Result<Vec<Owner>> {
        let mut owners = Vec::new();
        for file in std::fs::read_dir(self.root.join("owners"))? {
            let file = file?;
            if file
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let id = file
                    .path()
                    .file_stem()
                    .and_then(|id| id.to_str())
                    .context("invalid owner id")?
                    .to_owned();
                if let Some(owner) = self.live_owner(&id)? {
                    owners.push(owner);
                }
            }
        }
        owners.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(owners)
    }

    pub fn supports(&self, identity: &Identity) -> bool {
        identity
            .session
            .as_deref()
            .is_some_and(|path| self.journal_id(path).is_ok())
    }

    pub fn scope(&self, inbox: bruh_core::Inbox) -> Scope {
        Scope {
            inner: Arc::new(ScopeState {
                directory: self.clone(),
                inbox,
                admission: Mutex::new(()),
                #[cfg(test)]
                admission_observer: Mutex::new(None),
                #[cfg(test)]
                authorization_hook: Mutex::new(None),
                closed: CancellationToken::new(),
            }),
        }
    }

    pub fn external(&self) -> Client {
        Client {
            directory: self.clone(),
            grant: None,
            scope: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn grant(&self, sender: Sender) -> Result<Client> {
        self.grant_scoped(sender, None)
    }

    fn grant_scoped(&self, sender: Sender, scope: Option<Weak<ScopeState>>) -> Result<Client> {
        if let Some(scope) = &scope {
            scope
                .upgrade()
                .context("source owner scope ended")?
                .validate()?;
        }
        let source = sender.source().map_err(anyhow::Error::msg)?;
        ensure!(
            self.supports(&source.identity),
            "source session is outside messaging scope"
        );
        let source_path = source
            .identity
            .session
            .as_ref()
            .context("a messaging grant requires a saved session")?;
        let endpoint = endpoints()
            .lock()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .find(|endpoint| {
                let Some(root) = endpoint.recipient.identity().session.as_ref() else {
                    return false;
                };
                root == source_path && endpoint.owner.identity == source.identity
            })
            .context("the source session has no live messaging owner")?;
        ensure!(
            !endpoint.closed.is_cancelled(),
            "the source session owner has closed"
        );
        let id = uuid::Uuid::new_v4().to_string();
        endpoint.grants.lock().unwrap().insert(
            id.clone(),
            IssuedGrant {
                sender: sender.clone(),
                scope: scope.clone(),
            },
        );
        let location = GrantLocation {
            socket: endpoint.owner.socket.clone(),
            owner: endpoint.owner.identity.clone(),
            agent: source.agent,
        };
        if let Err(error) = atomic(&self.path("grants", &id, "json"), &location) {
            endpoint.grants.lock().unwrap().remove(&id);
            return Err(error);
        }
        Ok(Client {
            directory: self.clone(),
            grant: Some(Arc::new(Grant {
                id,
                sender,
                directory: self.clone(),
                endpoint: Arc::downgrade(&endpoint),
            })),
            scope,
        })
    }

    pub async fn register(&self, recipient: Recipient) -> Result<Registration> {
        recipient.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            self.supports(recipient.identity()),
            "recipient session is outside messaging scope"
        );
        let path = recipient
            .identity()
            .session
            .clone()
            .context("an unsaved session cannot receive messages")?;
        let id = self.journal_id(&path)?;
        let lease = secure_file(&self.path("owners", &id, "lock"))?;
        lease
            .try_lock()
            .context("this session already has a messaging owner")?;
        let socket_dir = PathBuf::from(format!("/tmp/bruh-session-messaging-{}", unsafe {
            libc::geteuid()
        }));
        let socket = socket_dir.join(format!("{}.sock", uuid::Uuid::new_v4()));
        let listener = crate::socket::bind(&socket)?;
        sweep_stale_sockets(&socket_dir, &socket, Duration::from_secs(5));
        let owner = Owner {
            id,
            identity: recipient.identity().clone(),
            socket,
            token: uuid::Uuid::new_v4().to_string(),
        };
        let errors = Arc::new(Mutex::new(HashSet::new()));
        let changed = Arc::new(tokio::sync::Notify::new());
        let endpoint = Arc::new(Endpoint {
            directory: self.clone(),
            recipient,
            owner,
            grants: Mutex::new(HashMap::new()),
            ledger: Arc::new(LedgerWriter {
                directory: self.clone(),
                errors: errors.clone(),
                changed: changed.clone(),
                pending: Mutex::default(),
                draining: Mutex::default(),
            }),
            errors,
            changed,
            #[cfg(test)]
            wait_entered: tokio::sync::Notify::new(),
            #[cfg(test)]
            reply_gate: Mutex::new(None),
            #[cfg(test)]
            authorization_gate: Mutex::new(None),
            #[cfg(test)]
            admission_gate: Mutex::new(None),
            #[cfg(test)]
            authorization_response: Mutex::new(None),
            closed: CancellationToken::new(),
        });
        if let Err(error) = atomic(
            &self.path("owners", &endpoint.owner.id, "json"),
            &endpoint.owner,
        ) {
            let _ = std::fs::remove_file(&endpoint.owner.socket);
            return Err(error);
        }
        endpoints()
            .lock()
            .unwrap()
            .insert(path, Arc::downgrade(&endpoint));
        let closed = endpoint.closed.clone();
        use crate::connect::bruh::web::v1::BruhServiceExt as _;
        let service = connectrpc::ConnectRpcService::new(
            endpoint.clone().register(connectrpc::Router::new()),
        );
        let task = tokio::spawn(crate::socket::serve_unix(listener, service, async move {
            closed.cancelled().await
        }));
        Ok(Registration {
            endpoint,
            lease: Some(lease),
            task: Some(task),
        })
    }

    fn channel(&self, _operation: &str, path: PathBuf) -> crate::socket::Channel {
        #[cfg(test)]
        {
            let factory = self.channel_factory.lock().unwrap().clone();
            if let Some(factory) = factory {
                return factory(_operation, &path);
            }
        }
        crate::socket::Channel::unix(path)
    }

    fn source_location(&self, grant: &str) -> Result<GrantLocation> {
        identifier(grant)?;
        let location: GrantLocation = read(&self.path("grants", grant, "json"))?;
        let Some(path) = location.owner.session.as_ref() else {
            bail!("invalid source owner");
        };
        let id = self.journal_id(path)?;
        ensure!(
            self.live_owner(&id)?.is_some_and(
                |owner| owner.identity == location.owner && owner.socket == location.socket
            ),
            "source owner is no longer live"
        );
        Ok(location)
    }

    async fn authorize(
        &self,
        grant: &str,
        recipient: &Identity,
        request_id: &str,
        kind: Kind,
        message: &str,
    ) -> Result<Envelope> {
        let location = self.source_location(grant)?;
        let response = admission_rpc("source authorization", async {
            self.channel("source authorization", location.socket)
                .client()
                .authorize_session_message(pb::AuthorizeSessionMessageRequest {
                    grant: grant.to_owned(),
                    request_id: request_id.to_owned(),
                    recipient: rpc::identity_to_proto(recipient).into(),
                    kind: rpc::kind_to_proto(kind).into(),
                    message: message.to_owned(),
                    ..Default::default()
                })
                .await
        })
        .await?;
        let response = response.into_owned();
        let authorization = rpc::authorization_from_proto(
            response
                .authorization
                .as_option()
                .context("source returned no authorization")?,
        )?;
        ensure!(
            authorization.recipient == *recipient
                && authorization.envelope.source.identity == location.owner
                && authorization.envelope.source.agent == location.agent
                && authorization.envelope.request_id == request_id
                && authorization.envelope.kind == kind
                && authorization.envelope.message == message,
            "source authorization does not match the immutable send"
        );
        Ok(authorization.envelope)
    }

    async fn source(&self, grant: Option<&str>) -> Result<Source> {
        let Some(grant) = grant else {
            return Ok(Source {
                identity: Identity {
                    owner: "external".into(),
                    generation: 0,
                    session: None,
                },
                agent: "external".into(),
            });
        };
        let location = self.source_location(grant)?;
        let response = admission_rpc("source lookup", async {
            self.channel("source lookup", location.socket)
                .client()
                .validate_session_message_source(pb::ValidateSessionMessageSourceRequest {
                    grant: grant.to_owned(),
                    ..Default::default()
                })
                .await
        })
        .await?;
        let source = response.into_owned();
        rpc::source_from_proto(
            source
                .source
                .as_option()
                .context("source authority returned no source")?,
        )
    }

    fn external_token(&self, request_id: &str, create: bool) -> Result<String> {
        identifier(request_id)?;
        let credential = self.path("external", request_id, "json");
        if !create {
            return self
                .synced_record::<ExternalReceipt>(&credential)
                .map(|receipt| receipt.token)
                .context("external receipt authority is unavailable");
        }
        self.transaction(request_id, |path| {
            let existing = if path.try_exists()? {
                Some(read::<Entry>(path)?)
            } else {
                None
            };
            ensure!(
                existing
                    .as_ref()
                    .is_none_or(|entry| entry.external_token.is_some()),
                "request has no external receipt authority"
            );
            if credential.try_exists()? {
                return Ok(self.synced_record::<ExternalReceipt>(&credential)?.token);
            }
            ensure!(
                existing.is_none(),
                "external receipt authority is unavailable"
            );
            let token = uuid::Uuid::new_v4().to_string();
            self.store(
                &credential,
                &ExternalReceipt {
                    token: token.clone(),
                },
                None,
            )?;
            Ok(token)
        })
    }

    fn authorized(
        &self,
        entry: &Entry,
        source: &Source,
        external_token: Option<&str>,
    ) -> Result<()> {
        match (&entry.external_token, external_token) {
            (Some(expected), Some(supplied))
                if source.identity.owner == "external"
                    && entry.envelope.source.identity.owner == "external" =>
            {
                ensure!(
                    bool::from(expected.as_bytes().ct_eq(supplied.as_bytes())),
                    "external receipt authority is invalid"
                );
            }
            (None, None) if source.identity.owner != "external" => {
                ensure!(
                    entry.envelope.source == *source,
                    "request belongs to another source grant"
                );
            }
            _ => bail!("request is not authorized for this source"),
        }
        Ok(())
    }

    fn interrupted(&self, id: &str) -> Result<Outcome> {
        self.transaction(id, |path| self.interrupted_at(path, None))
    }

    fn interrupted_at(
        &self,
        path: &Path,
        errors: Option<&Mutex<HashSet<String>>>,
    ) -> Result<Outcome> {
        let mut entry = self.checked_entry(path, errors)?;
        if entry.has_terminal_outcome() {
            return entry.terminal_outcome().context("durable outcome is unavailable");
        }
        let outcome = Outcome {
            receipt: entry.receipt.clone(),
            status: OutcomeStatus::Interrupted,
            text: match entry.receipt.kind {
                Kind::Note => "The session owner ended; the note may have been delivered. It will not be replayed.",
                Kind::Request => "The session owner ended; admission or execution may have occurred. The request will not be replayed.",
            }.into(),
        };
        entry.outcome = Some(outcome.clone());
        self.write_entry(path, &mut entry, errors)?;
        Ok(public_outcome(outcome))
    }
}

pub struct Scope {
    inner: Arc<ScopeState>,
}

struct ScopeState {
    directory: Directory,
    inbox: bruh_core::Inbox,
    admission: Mutex<()>,
    #[cfg(test)]
    admission_observer: Mutex<Option<std::sync::mpsc::Sender<ScopeAdmission>>>,
    #[cfg(test)]
    authorization_hook: Mutex<Option<AuthorizationHook>>,
    closed: CancellationToken,
}

impl ScopeState {
    #[cfg(not(test))]
    fn lock_admission(&self) -> std::sync::MutexGuard<'_, ()> {
        self.admission.lock().unwrap()
    }

    #[cfg(test)]
    fn lock_admission(&self) -> std::sync::MutexGuard<'_, ()> {
        match self.admission.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                let observer = self.admission_observer.lock().unwrap().take();
                if let Some(observer) = &observer {
                    observer.send(ScopeAdmission::Waiting).unwrap();
                }
                let guard = self.admission.lock().unwrap();
                if let Some(observer) = observer {
                    observer.send(ScopeAdmission::Acquired).unwrap();
                }
                guard
            }
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.closed.is_cancelled(), "source owner scope ended");
        let source = self
            .inbox
            .sender("root")
            .source()
            .map_err(anyhow::Error::msg)?;
        ensure!(
            self.directory.supports(&source.identity),
            "source session is outside messaging scope"
        );
        Ok(())
    }
}

impl Scope {
    pub fn grant(&self) -> Result<Client> {
        self.inner.validate()?;
        Ok(Client {
            directory: self.inner.directory.clone(),
            grant: None,
            scope: Some(Arc::downgrade(&self.inner)),
        })
    }

    pub fn revoke(&self) {
        let _admission = self.inner.lock_admission();
        self.inner.closed.cancel();
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.revoke();
    }
}

struct IssuedGrant {
    sender: Sender,
    scope: Option<Weak<ScopeState>>,
}

impl IssuedGrant {
    fn authorize(
        &self,
        recipient: Identity,
        request_id: String,
        kind: Kind,
        message: String,
    ) -> Result<Authorization, String> {
        let scope = self
            .scope
            .as_ref()
            .map(|scope| scope.upgrade().ok_or("source owner scope ended"))
            .transpose()?;
        let _admission = scope.as_ref().map(|scope| scope.lock_admission());
        if scope
            .as_ref()
            .is_some_and(|scope| scope.closed.is_cancelled())
        {
            return Err("source owner scope ended".into());
        }
        self.sender.with_source(|source| {
            #[cfg(test)]
            if let Some(scope) = &scope {
                let hook = scope.authorization_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            Authorization {
                recipient,
                envelope: Envelope {
                    request_id,
                    source: source.clone(),
                    kind,
                    message,
                },
            }
        })
    }

    fn source(&self) -> Result<Source, String> {
        if let Some(scope) = &self.scope {
            scope
                .upgrade()
                .ok_or("source owner scope ended")?
                .validate()
                .map_err(|_| "source owner scope ended")?;
        }
        self.sender.source()
    }
}

struct Grant {
    id: String,
    sender: Sender,
    directory: Directory,
    endpoint: Weak<Endpoint>,
}
impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(endpoint) = self.endpoint.upgrade() {
            endpoint.grants.lock().unwrap().remove(&self.id);
        }
        let _ = std::fs::remove_file(self.directory.path("grants", &self.id, "json"));
    }
}

#[derive(Clone)]
pub struct Client {
    directory: Directory,
    grant: Option<Arc<Grant>>,
    scope: Option<Weak<ScopeState>>,
}
impl Client {
    fn capture_scope(&self) -> Result<SnapshotClient> {
        let scope = self.scope.as_ref().context("no source scope")?;
        let owner = scope.upgrade().context("source owner scope ended")?;
        owner.validate()?;
        Ok(SnapshotClient {
            directory: self.directory.clone(),
            sender: owner.inbox.sender("root"),
            scope: scope.clone(),
        })
    }

    fn check(&self) -> Result<()> {
        if let Some(scope) = &self.scope {
            scope
                .upgrade()
                .context("source owner scope ended")?
                .validate()?;
        }
        if let Some(grant) = &self.grant {
            grant.sender.source().map_err(anyhow::Error::msg)?;
            ensure!(
                grant
                    .endpoint
                    .upgrade()
                    .is_some_and(|endpoint| !endpoint.closed.is_cancelled()),
                "source owner has closed"
            );
        }
        Ok(())
    }

    pub async fn send_with_id(
        &self,
        request_id: &str,
        target: &str,
        message: &str,
        request: bool,
    ) -> Result<Receipt> {
        self.check()?;
        if self.grant.is_none() && self.scope.is_some() {
            let client = self
                .capture_scope()?
                .client()
                .await
                .map_err(anyhow::Error::msg)?;
            return client
                .send_fixed(request_id, target, message, request)
                .await;
        }
        self.send_fixed(request_id, target, message, request).await
    }

    async fn send_fixed(
        &self,
        request_id: &str,
        target: &str,
        message: &str,
        request: bool,
    ) -> Result<Receipt> {
        self.check()?;
        identifier(request_id)?;
        ensure!(
            !message.trim().is_empty() && message.len() <= MAX_MESSAGE_BYTES,
            "message must be nonempty and at most 1 MiB"
        );
        let id = self.directory.target(target)?;
        let source = self
            .directory
            .source(self.grant.as_ref().map(|grant| grant.id.as_str()))
            .await?;
        self.check()?;
        let (owner, external_token) = if let Ok(entry) = self.directory.entry(request_id) {
            let external_token = if self.grant.is_none() {
                Some(self.directory.external_token(request_id, false)?)
            } else {
                None
            };
            self.directory
                .authorized(&entry, &source, external_token.as_deref())?;
            ensure!(
                entry.target == id
                    && entry.envelope.source == source
                    && entry.envelope.message == message
                    && entry.envelope.kind == if request { Kind::Request } else { Kind::Note },
                "request id was already used with different input"
            );
            ensure!(
                entry.queued,
                "prior admission is uncertain; inspect its request id instead of resending"
            );
            let owner = self.directory.live_owner(&entry.target)?;
            let Some(owner) = owner.filter(|owner| owner.identity == entry.receipt.recipient)
            else {
                return self.directory.transaction(request_id, |path| {
                    let entry = self.directory.checked_entry(path, None)?;
                    self.directory
                        .authorized(&entry, &source, external_token.as_deref())?;
                    ensure!(
                        entry.queued
                            && entry.target == id
                            && entry.envelope.source == source
                            && entry.envelope.message == message
                            && entry.envelope.kind
                                == if request { Kind::Request } else { Kind::Note },
                        "prior admission is uncertain or request input changed; do not replay"
                    );
                    Ok(entry.receipt)
                });
            };
            (owner, external_token)
        } else {
            let owner = self
                .directory
                .live_owner(&id)?
                .context("target session is offline; messaging never resumes journals")?;
            let external_token = if self.grant.is_none() {
                Some(self.directory.external_token(request_id, true)?)
            } else {
                None
            };
            (owner, external_token)
        };
        let response = admission_rpc("recipient admission", async {
            self.directory.channel("recipient admission", owner.socket)
                .client()
                .send_session_message(pb::SendSessionMessageRequest {
                    request_id: request_id.to_owned(),
                    target: id,
                    owner_token: owner.token,
                    source_grant: self.grant.as_ref().map(|grant| grant.id.clone()),
                    external_receipt_token: external_token,
                    message: message.to_owned(),
                    request,
                    ..Default::default()
                })
                .await
        })
        .await
        .context("session message acknowledgement was lost or refused; do not automatically replay; inspect the request id")?;
        let response = response.into_owned();
        rpc::receipt_from_proto(
            response
                .receipt
                .as_option()
                .context("owner returned no receipt")?,
        )
    }
}

#[async_trait]
impl SessionMessenger for Client {
    fn snapshot(&self) -> Option<Arc<dyn SessionMessenger>> {
        self.check().ok()?;
        if self.grant.is_none() && self.scope.is_some() {
            Some(Arc::new(self.capture_scope().ok()?))
        } else {
            Some(Arc::new(self.clone()))
        }
    }

    async fn send(
        &self,
        target: &str,
        message: &str,
        request: bool,
    ) -> std::result::Result<Receipt, String> {
        let id = uuid::Uuid::new_v4().to_string();
        self.send_with_id(&id, target, message, request)
            .await
            .map_err(|error| {
                if self.grant.is_some() || self.scope.is_some() {
                    if error.is::<tokio::time::error::Elapsed>() {
                        return format!("request {id}: session message admission timed out and is uncertain; no replay was attempted");
                    }
                    format!("request {id}: session message admission failed or is uncertain; no replay was attempted")
                } else {
                    format!("request {id}: {error:#}")
                }
            })
    }

    async fn wait(&self, request_id: &str) -> std::result::Result<Outcome, String> {
        async {
            self.check()?;
            if self.grant.is_none() && self.scope.is_some() {
                return self
                    .capture_scope()?
                    .client()
                    .await
                    .map_err(anyhow::Error::msg)?
                    .wait(request_id)
                    .await
                    .map_err(anyhow::Error::msg);
            }
            let external_token = if self.grant.is_none() {
                Some(self.directory.external_token(request_id, false)?)
            } else {
                None
            };
            let source = self
                .directory
                .source(self.grant.as_ref().map(|grant| grant.id.as_str()))
                .await?;
            self.check()?;
            let entry = self.directory.entry(request_id)?;
            self.directory
                .authorized(&entry, &source, external_token.as_deref())?;
            let owner = self.directory.live_owner(&entry.target)?;
            let Some(owner) = owner.filter(|owner| owner.identity == entry.receipt.recipient)
            else {
                return self.directory.interrupted(request_id);
            };
            let response = crate::socket::Channel::unix(owner.socket)
                .client()
                .wait_session_message(pb::WaitSessionMessageRequest {
                    request_id: request_id.to_owned(),
                    owner_token: owner.token,
                    source_grant: self.grant.as_ref().map(|grant| grant.id.clone()),
                    external_receipt_token: external_token.clone(),
                    ..Default::default()
                })
                .await;
            self.check()?;
            let source = self
                .directory
                .source(self.grant.as_ref().map(|grant| grant.id.as_str()))
                .await?;
            self.check()?;
            let entry = self.directory.entry(request_id)?;
            self.directory
                .authorized(&entry, &source, external_token.as_deref())?;
            match response {
                Ok(response) => {
                    let response = response.into_owned();
                    rpc::outcome_from_proto(
                        response
                            .outcome
                            .as_option()
                            .context("owner returned no outcome")?,
                    ).map(public_outcome)
                }
                Err(error) => {
                    if self
                        .directory
                        .live_owner(&entry.target)?
                        .is_some_and(|owner| owner.identity == entry.receipt.recipient)
                    {
                        Err(error.into())
                    } else {
                        self.directory.interrupted(request_id)
                    }
                }
            }
        }
        .await
        .map_err(|error: anyhow::Error| {
            if self.grant.is_some() || self.scope.is_some() {
                "session reply is unavailable, uncertain, or not authorized for this source"
                    .to_owned()
            } else {
                format!("{error:#}")
            }
        })
    }
}

#[derive(Clone)]
struct SnapshotClient {
    directory: Directory,
    sender: Sender,
    scope: Weak<ScopeState>,
}

impl SnapshotClient {
    async fn client(&self) -> Result<Client, String> {
        for _ in 0..100 {
            self.scope
                .upgrade()
                .ok_or("source owner scope ended")?
                .validate()
                .map_err(|_| "source owner scope ended")?;
            let source = self
                .sender
                .source()
                .map_err(|_| "source session authority expired")?;
            let ready = endpoints()
                .lock()
                .unwrap()
                .values()
                .filter_map(Weak::upgrade)
                .any(|endpoint| {
                    endpoint.owner.identity == source.identity && !endpoint.closed.is_cancelled()
                });
            if ready {
                return self
                    .directory
                    .grant_scoped(self.sender.clone(), Some(self.scope.clone()))
                    .map_err(|_| "source messaging authority could not be captured".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("source session messaging owner is not available".to_owned())
    }
}

#[async_trait]
impl SessionMessenger for SnapshotClient {
    fn snapshot(&self) -> Option<Arc<dyn SessionMessenger>> {
        self.scope.upgrade()?.validate().ok()?;
        self.sender.source().ok()?;
        Some(Arc::new(self.clone()))
    }

    async fn send(&self, target: &str, message: &str, request: bool) -> Result<Receipt, String> {
        self.client().await?.send(target, message, request).await
    }

    async fn wait(&self, request_id: &str) -> Result<Outcome, String> {
        self.client().await?.wait(request_id).await
    }
}

pub struct Registration {
    endpoint: Arc<Endpoint>,
    lease: Option<File>,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
}
impl Registration {
    /// Revoke the endpoint and wait for its server to end. Dropped before
    /// that, it aborts the server.
    pub async fn close(mut self) {
        self.revoke();
        if let Some(task) = self.task.as_mut() {
            let _ = task.await;
        }
        self.task = None;
    }

    /// [`Self::close`] within `deadline`; after it the server is aborted.
    /// Returns whether it ended by itself.
    pub async fn close_within(self, deadline: std::time::Duration) -> bool {
        tokio::time::timeout(deadline, self.close()).await.is_ok()
    }

    fn revoke(&mut self) {
        self.endpoint.recipient.revoke();
        // An earlier settlement may already have handed off its facts. Drain
        // them before making this owner unavailable for receipt reads.
        self.endpoint.ledger.flush();
        self.endpoint.closed.cancel();
        if let Some(path) = &self.endpoint.owner.identity.session {
            let mut all = endpoints().lock().unwrap();
            if all
                .get(path)
                .and_then(Weak::upgrade)
                .is_some_and(|endpoint| Arc::ptr_eq(&endpoint, &self.endpoint))
            {
                all.remove(path);
            }
        }
        self.endpoint.grants.lock().unwrap().clear();
        if let Some(lease) = self.lease.take() {
            let path = self
                .endpoint
                .directory
                .path("owners", &self.endpoint.owner.id, "json");
            if read::<Owner>(&path)
                .is_ok_and(|owner| owner.identity == self.endpoint.owner.identity)
            {
                let _ = std::fs::remove_file(path);
            }
            let _ = lease.unlock();
        }
        let _ = std::fs::remove_file(&self.endpoint.owner.socket);
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.revoke();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct ReplyGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct Endpoint {
    directory: Directory,
    recipient: Recipient,
    owner: Owner,
    grants: Mutex<HashMap<String, IssuedGrant>>,
    ledger: Arc<LedgerWriter>,
    errors: Arc<Mutex<HashSet<String>>>,
    changed: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    wait_entered: tokio::sync::Notify,
    #[cfg(test)]
    reply_gate: Mutex<Option<Arc<ReplyGate>>>,
    #[cfg(test)]
    authorization_gate: Mutex<Option<Arc<ReplyGate>>>,
    #[cfg(test)]
    admission_gate: Mutex<Option<Arc<ReplyGate>>>,
    #[cfg(test)]
    authorization_response: Mutex<Option<Authorization>>,
    closed: CancellationToken,
}
impl Endpoint {
    fn owner_authority(&self, token: &str) -> Result<()> {
        ensure!(
            !self.closed.is_cancelled() && token == self.owner.token,
            "session owner capability is stale or invalid"
        );
        ensure!(
            self.directory.supports(self.recipient.identity()),
            "recipient session is outside messaging scope"
        );
        Ok(())
    }

    fn authorize_message(
        &self,
        request: pb::AuthorizeSessionMessageRequest,
    ) -> Result<Authorization> {
        ensure!(!self.closed.is_cancelled(), "source owner has closed");
        self.recipient.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            self.directory.supports(&self.owner.identity),
            "source session is outside messaging scope"
        );
        identifier(&request.grant)?;
        identifier(&request.request_id)?;
        ensure!(
            !request.message.trim().is_empty() && request.message.len() <= MAX_MESSAGE_BYTES,
            "message must be nonempty and at most 1 MiB"
        );
        let recipient = rpc::identity_from_proto(
            request
                .recipient
                .as_option()
                .context("missing recipient identity")?,
        );
        ensure!(
            self.directory.supports(&recipient),
            "recipient session is outside messaging scope"
        );
        let kind = rpc::kind_from_proto(request.kind.as_known().context("unknown message kind")?)?;
        let authorization = self
            .grants
            .lock()
            .unwrap()
            .get(&request.grant)
            .context("source grant is no longer live")?
            .authorize(recipient, request.request_id, kind, request.message)
            .map_err(anyhow::Error::msg)?;
        ensure!(
            authorization.envelope.source.identity == self.owner.identity,
            "source grant belongs to another owner"
        );
        ensure!(
            authorization.recipient != authorization.envelope.source.identity,
            "a session cannot send a message to itself"
        );
        Ok(authorization)
    }

    async fn send_message(&self, request: pb::SendSessionMessageRequest) -> Result<Receipt> {
        self.owner_authority(&request.owner_token)?;
        ensure!(
            request.source_grant.is_some() != request.external_receipt_token.is_some(),
            "exactly one source capability is required"
        );
        if let Some(token) = &request.external_receipt_token {
            identifier(token)?;
        }
        identifier(&request.request_id)?;
        ensure!(
            self.directory.target(&request.target)? == self.owner.id,
            "wrong recipient"
        );
        ensure!(
            !request.message.trim().is_empty() && request.message.len() <= MAX_MESSAGE_BYTES,
            "message must be nonempty and at most 1 MiB"
        );
        let kind = if request.request {
            Kind::Request
        } else {
            Kind::Note
        };
        let envelope = if let Some(grant) = &request.source_grant {
            self.directory
                .authorize(
                    grant,
                    self.recipient.identity(),
                    &request.request_id,
                    kind,
                    &request.message,
                )
                .await?
        } else {
            Envelope {
                request_id: request.request_id.clone(),
                source: self.directory.source(None).await?,
                kind,
                message: request.message,
            }
        };
        #[cfg(test)]
        pause_at(&self.admission_gate).await;
        self.owner_authority(&request.owner_token)?;
        let external_token = request.external_receipt_token.clone();
        self.directory.transaction(&request.request_id, |path| {
            ensure!(
                !self.errors.lock().unwrap().contains(&request.request_id),
                "durable session message storage failed; admission is uncertain"
            );
            if path.try_exists()? {
                let entry = self
                    .directory
                    .checked_entry(path, Some(self.errors.as_ref()))?;
                self.directory
                    .authorized(&entry, &envelope.source, external_token.as_deref())?;
                ensure!(
                    entry.target == self.owner.id && entry.envelope == envelope,
                    "request id was already used with different input"
                );
                ensure!(
                    entry.receipt.recipient == self.owner.identity,
                    "request belongs to another owner incarnation"
                );
                ensure!(entry.queued, "prior admission is uncertain; do not replay");
                return Ok(entry.receipt);
            }
            // Looking up a durable duplicate isn't new admission. Any new
            // receipt still needs a live matching inbox before writing.
            self.recipient.validate().map_err(anyhow::Error::msg)?;
            let receipt = Receipt {
                request_id: envelope.request_id.clone(),
                recipient: self.recipient.identity().clone(),
                kind: envelope.kind,
            };
            let mut entry = Entry {
                target: self.owner.id.clone(),
                envelope: envelope.clone(),
                receipt: receipt.clone(),
                queued: false,
                acceptance: None,
                outcome: None,
                external_token,
                storage_failed: false,
            };
            entry.ensure_capacity()?;
            self.directory
                .write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
            let observer = self.ledger.clone();
            match self.recipient.admit(envelope, observer) {
                Ok(admitted) => {
                    entry.queued = true;
                    entry.receipt = admitted;
                    self.directory
                        .write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
                    Ok(entry.receipt)
                }
                Err(error) => {
                    entry.outcome = Some(bounded_outcome(Outcome {
                        receipt,
                        status: OutcomeStatus::Discarded,
                        text: error.clone(),
                    }));
                    self.directory
                        .write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
                    bail!("{error}")
                }
            }
        })
    }

    async fn wait_message(&self, request: pb::WaitSessionMessageRequest) -> Result<Outcome> {
        self.owner_authority(&request.owner_token)?;
        // A registered owner can serve its own durable receipts after it
        // closes admission. An already queued request may be settling now.
        ensure!(
            request.source_grant.is_some() != request.external_receipt_token.is_some(),
            "exactly one source capability is required"
        );
        let external_token = request.external_receipt_token.clone();
        let source = self
            .directory
            .source(request.source_grant.as_deref())
            .await?;
        #[cfg(test)]
        self.wait_entered.notify_one();
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let entry = self.directory.transaction(&request.request_id, |path| {
                self.directory
                    .checked_entry(path, Some(self.errors.as_ref()))
            })?;
            self.directory
                .authorized(&entry, &source, external_token.as_deref())?;
            ensure!(
                entry.receipt.recipient == self.owner.identity,
                "request belongs to another owner incarnation"
            );
            if entry.has_terminal_outcome() {
                let source = self
                    .directory
                    .source(request.source_grant.as_deref())
                    .await?;
                self.directory
                    .authorized(&entry, &source, external_token.as_deref())?;
                #[cfg(test)]
                {
                    let gate = self.reply_gate.lock().unwrap().clone();
                    if let Some(gate) = gate {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                }
                return self.directory.transaction(&request.request_id, |path| {
                    let entry = self
                        .directory
                        .checked_entry(path, Some(self.errors.as_ref()))?;
                    self.directory
                        .authorized(&entry, &source, external_token.as_deref())?;
                    entry.terminal_outcome().context("durable outcome is unavailable")
                });
            }
            if !entry.queued {
                self.recipient.validate().map_err(anyhow::Error::msg)?;
            }
            tokio::select! {
                _ = self.closed.cancelled() => return self.directory.transaction(&request.request_id, |path| {
                    self.directory.interrupted_at(path, Some(self.errors.as_ref()))
                }),
                _ = changed => {},
            }
        }
    }
}

enum LedgerFact {
    Accepted(Acceptance),
    Finished(Outcome),
}

struct LedgerWriter {
    directory: Directory,
    errors: Arc<Mutex<HashSet<String>>>,
    changed: Arc<tokio::sync::Notify>,
    pending: Mutex<VecDeque<LedgerFact>>,
    draining: Mutex<()>,
}

impl LedgerWriter {
    fn persist(&self, fact: LedgerFact) {
        let (id, phase) = match &fact {
            LedgerFact::Accepted(acceptance) => (&acceptance.receipt.request_id, "acceptance"),
            LedgerFact::Finished(outcome) => (&outcome.receipt.request_id, "outcome"),
        };
        let id = id.clone();
        let result = self.directory.transaction(&id, |path| {
            let result = (|| {
                let mut entry: Entry = read(path)?;
                if entry.outcome.is_none() {
                    match fact {
                        LedgerFact::Accepted(acceptance) => entry.acceptance = Some(acceptance),
                        LedgerFact::Finished(outcome) => entry.outcome = Some(bounded_outcome(outcome)),
                    }
                    self.directory.write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
                }
                Ok(())
            })();
            if result.is_err() {
                self.errors.lock().unwrap().insert(id.clone());
            }
            result
        });
        if let Err(error) = result {
            self.errors.lock().unwrap().insert(id);
            report(format!("session messaging: could not persist {phase}: {error:#}"));
        }
        self.changed.notify_waiters();
    }
}

impl Observer for LedgerWriter {
    fn accepted(&self, acceptance: Acceptance) {
        self.pending.lock().unwrap().push_back(LedgerFact::Accepted(acceptance));
    }

    fn finished(&self, outcome: Outcome) {
        self.pending.lock().unwrap().push_back(LedgerFact::Finished(outcome));
    }

    fn flush(&self) {
        // Serialize batches, but never hold the handoff mutex during I/O.
        let _draining = self.draining.lock().unwrap();
        let batch = std::mem::take(&mut *self.pending.lock().unwrap());
        for fact in batch {
            self.persist(fact);
        }
    }
}
