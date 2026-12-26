use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// An opaque identity supplied by a configuration source.
///
/// It deliberately has equality but no ordering or arithmetic. An ETag, content
/// digest, or in-memory generation all fit without consumers interpreting it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SourceVersion(Arc<[u8]>);

impl SourceVersion {
    pub fn new(value: impl Into<Vec<u8>>) -> Self {
        Self(Arc::from(value.into()))
    }
}

impl From<u64> for SourceVersion {
    fn from(value: u64) -> Self {
        Self::new(value.to_be_bytes().to_vec())
    }
}

impl fmt::Debug for SourceVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Versions can be remote tokens. Their value is not useful in ordinary
        // diagnostics and may itself disclose source details.
        f.write_str("SourceVersion(..)")
    }
}

/// Where relative values in one complete load are rooted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigOrigin {
    base_dir: Option<PathBuf>,
}

impl ConfigOrigin {
    pub fn detached() -> Self {
        Self::default()
    }

    pub fn rooted(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: Some(base_dir.into()),
        }
    }

    pub fn base_dir(&self) -> Option<&Path> {
        self.base_dir.as_deref()
    }
}

/// One authoritative, complete read from a loader.
#[derive(Debug, Clone)]
pub struct Loaded<C> {
    pub source_version: SourceVersion,
    pub value: C,
    pub origin: ConfigOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError {
    summary: String,
}

impl LoadError {
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: bounded(summary.into()),
        }
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl std::error::Error for LoadError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    summary: String,
}

impl ValidationError {
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: bounded(summary.into()),
        }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

impl std::error::Error for ValidationError {}

/// An edge from a loader. The value is always obtained with `load`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderEvent {
    Invalidated,
    Degraded(String),
}

#[async_trait]
pub trait ConfigLoader<C>: Send + Sync + 'static {
    async fn load(&self) -> Result<Loaded<C>, LoadError>;
    fn changes(&self) -> BoxStream<'static, LoaderEvent>;
}

/// One accepted application value. Snapshots never change after publication.
#[derive(Debug)]
pub struct ConfigSnapshot<C> {
    pub revision: u64,
    pub source_version: SourceVersion,
    pub value: Arc<C>,
    pub origin: ConfigOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    Load,
    Validation,
    LoaderDegraded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub summary: String,
}

type Validator<C> = dyn Fn(C, &ConfigOrigin) -> Result<C, ValidationError> + Send + Sync + 'static;

enum Command {
    Settle(oneshot::Sender<()>),
    Close(oneshot::Sender<()>),
}

/// Cloneable read/barrier side of a live configuration hub.
#[derive(Clone)]
pub struct ConfigHandle<C> {
    current: Arc<Mutex<Arc<ConfigSnapshot<C>>>>,
    updates: watch::Receiver<Arc<ConfigSnapshot<C>>>,
    diagnostics: broadcast::Sender<Diagnostic>,
    commands: mpsc::Sender<Command>,
}

impl<C> ConfigHandle<C> {
    pub fn current(&self) -> Arc<ConfigSnapshot<C>> {
        Arc::clone(&self.current.lock().unwrap())
    }

    /// Serialize a short publication against acceptance of a newer snapshot.
    /// The callback must not re-enter the hub or do slow work while it holds
    /// the acceptance lock.
    ///
    /// # Panics
    /// If the callback unwinds, it poisons the acceptance lock: subsequent
    /// reads and attempts to accept updates will panic.
    pub fn with_current<R>(&self, f: impl FnOnce(&ConfigSnapshot<C>) -> R) -> R {
        f(&self.current.lock().unwrap())
    }

    /// Test probe for publication callers in other workspace crates.
    #[doc(hidden)]
    #[cfg(feature = "test-support")]
    pub fn acceptance_is_locked(&self) -> bool {
        matches!(self.current.try_lock(), Err(std::sync::TryLockError::WouldBlock))
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<ConfigSnapshot<C>>> {
        self.updates.clone()
    }

    pub fn diagnostics(&self) -> broadcast::Receiver<Diagnostic> {
        self.diagnostics.subscribe()
    }

    /// Force one authoritative read through the same serialized driver used by
    /// notifications, then wait until it has been accepted or rejected.
    pub async fn settle(&self) -> Result<(), LoadError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Settle(tx))
            .await
            .map_err(|_| LoadError::new("configuration hub is closed"))?;
        rx.await
            .map_err(|_| LoadError::new("configuration hub closed before settling"))
    }
}

/// Owner of the loader task. Shutdown is explicit and awaitable.
pub struct ConfigHub<C> {
    handle: ConfigHandle<C>,
    task: JoinHandle<()>,
}

impl<C> ConfigHub<C>
where
    C: Clone + PartialEq + Send + Sync + 'static,
{
    pub async fn start(loader: Arc<dyn ConfigLoader<C>>) -> Result<Self, LoadError> {
        Self::start_validated(loader, |value, _| Ok(value)).await
    }

    pub async fn start_validated(
        loader: Arc<dyn ConfigLoader<C>>,
        validate: impl Fn(C, &ConfigOrigin) -> Result<C, ValidationError> + Send + Sync + 'static,
    ) -> Result<Self, LoadError> {
        // Arm first. A value changed while the initial read is in flight leaves
        // an edge waiting for the driver rather than becoming a startup race.
        let changes = loader.changes();
        let loaded = loader.load().await?;
        let value = validate(loaded.value, &loaded.origin)
            .map_err(|error| LoadError::new(format!("configuration rejected: {error}")))?;
        let initial = Arc::new(ConfigSnapshot {
            revision: 1,
            source_version: loaded.source_version,
            value: Arc::new(value),
            origin: loaded.origin,
        });
        let current = Arc::new(Mutex::new(Arc::clone(&initial)));
        let (updates_tx, updates) = watch::channel(initial);
        let (diagnostics, _) = broadcast::channel(32);
        let (commands, commands_rx) = mpsc::channel(8);
        let validator: Arc<Validator<C>> = Arc::new(validate);
        let task = tokio::spawn(drive(Driver {
            loader,
            changes,
            validator,
            current: Arc::clone(&current),
            updates: updates_tx,
            diagnostics: diagnostics.clone(),
            commands: commands_rx,
        }));
        Ok(Self {
            handle: ConfigHandle {
                current,
                updates,
                diagnostics,
                commands,
            },
            task,
        })
    }

    pub fn handle(&self) -> ConfigHandle<C> {
        self.handle.clone()
    }

    pub async fn close(self) {
        let (tx, rx) = oneshot::channel();
        if self.handle.commands.send(Command::Close(tx)).await.is_ok() {
            let _ = rx.await;
        }
        let _ = self.task.await;
    }
}

struct Driver<C> {
    loader: Arc<dyn ConfigLoader<C>>,
    changes: BoxStream<'static, LoaderEvent>,
    validator: Arc<Validator<C>>,
    current: Arc<Mutex<Arc<ConfigSnapshot<C>>>>,
    updates: watch::Sender<Arc<ConfigSnapshot<C>>>,
    diagnostics: broadcast::Sender<Diagnostic>,
    commands: mpsc::Receiver<Command>,
}

async fn drive<C>(mut driver: Driver<C>)
where
    C: Clone + PartialEq + Send + Sync + 'static,
{
    let mut settle = Vec::new();
    loop {
        tokio::select! {
            event = driver.changes.next() => match event {
                Some(LoaderEvent::Invalidated) => {
                    if !refresh(&mut driver, &mut settle).await { break; }
                }
                Some(LoaderEvent::Degraded(summary)) => {
                    diagnose(&driver, DiagnosticKind::LoaderDegraded, summary);
                }
                None => {
                    diagnose(&driver, DiagnosticKind::LoaderDegraded, "configuration loader stopped reporting changes".into());
                    // A dead notification source must not kill settle barriers.
                    while let Some(command) = driver.commands.recv().await {
                        match command {
                            Command::Settle(waiter) => {
                                settle.push(waiter);
                                if !refresh_without_changes(&mut driver, &mut settle).await { break; }
                            }
                            Command::Close(done) => { let _ = done.send(()); return; }
                        }
                    }
                    return;
                }
            },
            command = driver.commands.recv() => match command {
                Some(Command::Settle(waiter)) => {
                    settle.push(waiter);
                    if !refresh(&mut driver, &mut settle).await { break; }
                }
                Some(Command::Close(done)) => { let _ = done.send(()); break; }
                None => break,
            }
        }
    }
    for waiter in settle {
        let _ = waiter.send(());
    }
}

/// Read until no invalidation arrived during a read. Settle waiters that arrive
/// meanwhile join this same barrier instead of starting concurrent loads.
async fn refresh<C>(driver: &mut Driver<C>, settle: &mut Vec<oneshot::Sender<()>>) -> bool
where
    C: Clone + PartialEq + Send + Sync + 'static,
{
    let mut dirty = true;
    while dirty {
        dirty = false;
        let loader = Arc::clone(&driver.loader);
        let load = loader.load().fuse();
        tokio::pin!(load);
        loop {
            tokio::select! {
                loaded = &mut load => {
                    apply(driver, loaded);
                    break;
                }
                event = driver.changes.next() => match event {
                    Some(LoaderEvent::Invalidated) => dirty = true,
                    Some(LoaderEvent::Degraded(summary)) => {
                        diagnose(driver, DiagnosticKind::LoaderDegraded, summary);
                    }
                    None => {}
                },
                command = driver.commands.recv() => match command {
                    Some(Command::Settle(waiter)) => {
                        settle.push(waiter);
                        dirty = true;
                    }
                    Some(Command::Close(done)) => {
                        let _ = done.send(());
                        return false;
                    }
                    None => return false,
                }
            }
        }
        // If the load and an already-queued edge became ready together, select
        // may choose the load first. Drain ready hints before completing a
        // causal settle barrier so that scheduler order cannot lose freshness.
        loop {
            match driver.changes.next().now_or_never() {
                Some(Some(LoaderEvent::Invalidated)) => dirty = true,
                Some(Some(LoaderEvent::Degraded(summary))) => {
                    diagnose(driver, DiagnosticKind::LoaderDegraded, summary);
                }
                Some(None) | None => break,
            }
        }
    }
    for waiter in settle.drain(..) {
        let _ = waiter.send(());
    }
    true
}

async fn refresh_without_changes<C>(
    driver: &mut Driver<C>,
    settle: &mut Vec<oneshot::Sender<()>>,
) -> bool
where
    C: Clone + PartialEq + Send + Sync + 'static,
{
    let loader = Arc::clone(&driver.loader);
    let loaded = loader.load().await;
    apply(driver, loaded);
    for waiter in settle.drain(..) {
        let _ = waiter.send(());
    }
    true
}

fn apply<C>(driver: &Driver<C>, loaded: Result<Loaded<C>, LoadError>)
where
    C: Clone + PartialEq + Send + Sync + 'static,
{
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            diagnose(driver, DiagnosticKind::Load, error.to_string());
            return;
        }
    };
    let value = match (driver.validator)(loaded.value, &loaded.origin) {
        Ok(value) => value,
        Err(error) => {
            diagnose(driver, DiagnosticKind::Validation, error.to_string());
            return;
        }
    };
    let mut current = driver.current.lock().unwrap();
    if current.value.as_ref() == &value {
        return;
    }
    let snapshot = Arc::new(ConfigSnapshot {
        revision: current.revision + 1,
        source_version: loaded.source_version,
        value: Arc::new(value),
        origin: loaded.origin,
    });
    *current = Arc::clone(&snapshot);
    driver.updates.send_replace(snapshot);
}

fn diagnose<C>(driver: &Driver<C>, kind: DiagnosticKind, summary: String) {
    let _ = driver.diagnostics.send(Diagnostic {
        kind,
        summary: bounded(summary),
    });
}

fn bounded(mut text: String) -> String {
    const MAX: usize = 512;
    if text.len() <= MAX {
        return text;
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::stream;
    use tokio::sync::{Notify, broadcast};

    use super::*;
    use crate::MemoryLoader;

    #[tokio::test]
    async fn initial_value_is_revision_one_and_equal_values_are_noops() {
        let loader = MemoryLoader::new("one".to_string());
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        assert_eq!(handle.current().revision, 1);
        assert_eq!(handle.current().value.as_str(), "one");

        loader.invalidate();
        handle.settle().await.unwrap();
        assert_eq!(handle.current().revision, 1);

        loader.publish("one".to_string());
        handle.settle().await.unwrap();
        assert_eq!(handle.current().revision, 1);
        hub.close().await;
    }

    #[tokio::test]
    async fn changes_publish_immutable_revisioned_snapshots() {
        let loader = MemoryLoader::new(1_u32);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let old = handle.current();
        let mut updates = handle.subscribe();

        loader.publish(2);
        handle.settle().await.unwrap();
        updates.changed().await.unwrap();
        assert_eq!(updates.borrow().revision, 2);
        assert_eq!(*updates.borrow().value, 2);
        assert_eq!(*old.value, 1, "an accepted snapshot was mutated");
        hub.close().await;
    }

    #[tokio::test]
    async fn a_rejected_candidate_keeps_last_good_and_reports_it() {
        let loader = MemoryLoader::new(2_i32);
        let hub = ConfigHub::start_validated(loader.clone(), |value, _| {
            (value >= 0)
                .then_some(value)
                .ok_or_else(|| ValidationError::new("must not be negative"))
        })
        .await
        .unwrap();
        let handle = hub.handle();
        let mut diagnostics = handle.diagnostics();

        loader.publish(-1);
        handle.settle().await.unwrap();
        assert_eq!(*handle.current().value, 2);
        let diagnostic = diagnostics.recv().await.unwrap();
        assert_eq!(diagnostic.kind, DiagnosticKind::Validation);
        assert_eq!(diagnostic.summary, "must not be negative");
        hub.close().await;
    }

    #[tokio::test]
    async fn invalid_agent_limit_keeps_the_last_accepted_settings() {
        let loader = MemoryLoader::new(crate::Config::default());
        let hub = ConfigHub::start_validated(loader.clone(), crate::validate)
            .await
            .unwrap();
        let handle = hub.handle();
        assert_eq!(handle.current().value.agents.max_live, 50);

        let mut config = crate::Config::default();
        config.agents.max_live = 75;
        loader.publish(config.clone());
        handle.settle().await.unwrap();
        let accepted = handle.current();
        assert_eq!(accepted.value.agents.max_live, 75);
        let mut diagnostics = handle.diagnostics();

        config.agents.max_live = 0;
        loader.publish(config.clone());
        handle.settle().await.unwrap();
        assert_eq!(handle.current().revision, accepted.revision);
        assert_eq!(handle.current().value.agents.max_live, 75);
        let diagnostic = diagnostics.recv().await.unwrap();
        assert_eq!(diagnostic.kind, DiagnosticKind::Validation);
        assert_eq!(diagnostic.summary, "agents.max_live must be positive");

        config.agents.max_live = 2;
        loader.publish(config);
        handle.settle().await.unwrap();
        assert_eq!(handle.current().value.agents.max_live, 2);
        hub.close().await;
    }

    struct BlockingLoader {
        value: Mutex<u32>,
        changes: broadcast::Sender<LoaderEvent>,
        block: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    impl BlockingLoader {
        fn new(value: u32) -> Arc<Self> {
            let (changes, _) = broadcast::channel(8);
            Arc::new(Self {
                value: Mutex::new(value),
                changes,
                block: AtomicBool::new(false),
                entered: Notify::new(),
                release: Notify::new(),
            })
        }

        fn begin_blocking_read(&self) {
            self.block.store(true, Ordering::SeqCst);
            let _ = self.changes.send(LoaderEvent::Invalidated);
        }

        fn publish(&self, value: u32) {
            *self.value.lock().unwrap() = value;
            let _ = self.changes.send(LoaderEvent::Invalidated);
        }
    }

    #[async_trait]
    impl ConfigLoader<u32> for BlockingLoader {
        async fn load(&self) -> Result<Loaded<u32>, LoadError> {
            let value = *self.value.lock().unwrap();
            if self.block.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(Loaded {
                source_version: SourceVersion::from(value as u64),
                value,
                origin: ConfigOrigin::detached(),
            })
        }

        fn changes(&self) -> BoxStream<'static, LoaderEvent> {
            let receiver = self.changes.subscribe();
            Box::pin(stream::unfold(receiver, |mut receiver| async move {
                match receiver.recv().await {
                    Ok(event) => Some((event, receiver)),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        Some((LoaderEvent::Invalidated, receiver))
                    }
                    Err(broadcast::error::RecvError::Closed) => None,
                }
            }))
        }
    }

    #[tokio::test]
    async fn an_invalidation_during_load_cannot_lose_the_newest_value() {
        let loader = BlockingLoader::new(1);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();

        loader.begin_blocking_read();
        loader.entered.notified().await;
        loader.publish(3);
        loader.release.notify_one();
        handle.settle().await.unwrap();

        assert_eq!(*handle.current().value, 3);
        // The stale read may publish 1 as a no-op, but never as a revision. Only
        // the authoritative newest value advances the application revision.
        assert_eq!(handle.current().revision, 2);
        hub.close().await;
    }

    #[tokio::test]
    async fn loader_diagnostics_are_bounded() {
        let loader = MemoryLoader::new(1_u8);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let mut diagnostics = handle.diagnostics();
        loader.degrade("x".repeat(800));
        let diagnostic = diagnostics.recv().await.unwrap();
        assert_eq!(diagnostic.kind, DiagnosticKind::LoaderDegraded);
        assert!(diagnostic.summary.len() <= 515);
        hub.close().await;
    }
}
