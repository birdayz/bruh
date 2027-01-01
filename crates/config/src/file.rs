use std::hash::{Hash, Hasher};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures_util::stream::{self, BoxStream};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::{Config, ConfigLoader, ConfigOrigin, LoadError, Loaded, LoaderEvent, SourceVersion};

pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024;
const STABLE_READ_ATTEMPTS: usize = 4;
const RETRY_DELAY: Duration = Duration::from_millis(15);
/// How long to let a burst of filesystem events settle before reporting it.
const QUIET: Duration = Duration::from_millis(35);
/// How often the file is compared regardless of the platform watcher: where it
/// cannot report changes, and on macOS as a safety net.
const VERIFY: Duration = Duration::from_secs(5);

mod sys;

type Decode<C> = dyn Fn(&[u8]) -> Result<C, LoadError> + Send + Sync + 'static;

/// A complete-value file source with parent-directory observation.
///
/// Filesystem edges never carry values. `load` performs a bounded stable read
/// and fingerprints the bytes; malformed content remains an ordinary load
/// failure for the hub to retain as last-known-good state.
pub struct FileLoader<C> {
    path: PathBuf,
    default: C,
    decode: Arc<Decode<C>>,
    changes: broadcast::Sender<LoaderEvent>,
    /// The observer sleeps until the platform watcher or this socket wakes it. Shutting it
    /// down, or dropping it with the loader, stops the observer at once.
    stop: Option<UnixStream>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl<C> FileLoader<C>
where
    C: Clone + Send + Sync + 'static,
{
    pub fn new(
        path: impl Into<PathBuf>,
        default: C,
        decode: impl Fn(&[u8]) -> Result<C, LoadError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let path = path.into();
        let (changes, _) = broadcast::channel(16);
        let (stop, watcher) = match UnixStream::pair() {
            Ok((stop, stopped)) => {
                let (path, changes) = (path.clone(), changes.clone());
                let task = tokio::task::spawn_blocking(move || {
                    sys::watch_path(path, changes, stopped, VERIFY)
                });
                (Some(stop), Some(task))
            }
            Err(error) => {
                let _ = changes.send(LoaderEvent::Degraded(format!(
                    "could not start the configuration watcher: {error}"
                )));
                (None, None)
            }
        };
        Arc::new(Self {
            path,
            default,
            decode: Arc::new(decode),
            changes,
            stop,
            watcher: Mutex::new(watcher),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stop and reap the parent-directory observer.
    pub async fn close(&self) {
        if let Some(stop) = &self.stop {
            let _ = stop.shutdown(std::net::Shutdown::Both);
        }
        let task = self.watcher.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    async fn read(&self) -> Result<(Vec<u8>, FileIdentity), LoadError> {
        for attempt in 0..STABLE_READ_ATTEMPTS {
            let before = match tokio::fs::metadata(&self.path).await {
                Ok(metadata) => FileIdentity::of(&metadata),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok((Vec::new(), FileIdentity::Missing));
                }
                Err(error) => return Err(io_error("read configuration metadata", error)),
            };
            if before.len() > MAX_FILE_BYTES {
                return Err(LoadError::new(format!(
                    "configuration is larger than {MAX_FILE_BYTES} bytes"
                )));
            }
            let file = tokio::fs::File::open(&self.path)
                .await
                .map_err(|error| io_error("open configuration", error))?;
            let mut bytes = Vec::with_capacity(before.len() as usize);
            file.take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| io_error("read configuration", error))?;
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Err(LoadError::new(format!(
                    "configuration is larger than {MAX_FILE_BYTES} bytes"
                )));
            }
            let after = match tokio::fs::metadata(&self.path).await {
                Ok(metadata) => FileIdentity::of(&metadata),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileIdentity::Missing,
                Err(error) => return Err(io_error("recheck configuration", error)),
            };
            if before == after && before.len() == bytes.len() as u64 {
                return Ok((bytes, before));
            }
            if attempt + 1 < STABLE_READ_ATTEMPTS {
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
        Err(LoadError::new(
            "configuration kept changing during a bounded stable read",
        ))
    }
}

impl FileLoader<Config> {
    pub fn yaml(path: impl Into<PathBuf>) -> Arc<Self> {
        Self::new(path, Config::default(), |bytes| {
            let config = crate::schema::decode_yaml(bytes)
                .map_err(|error| LoadError::new(format!("parse configuration: {error}")))?;
            if config.version != 1 {
                return Err(LoadError::new(format!(
                    "unsupported configuration version {} (want 1)",
                    config.version
                )));
            }
            Ok(config)
        })
    }
}

#[async_trait]
impl<C> ConfigLoader<C> for FileLoader<C>
where
    C: Clone + Send + Sync + 'static,
{
    async fn load(&self) -> Result<Loaded<C>, LoadError> {
        let (bytes, identity) = self.read().await?;
        let (value, source_version) = if matches!(identity, FileIdentity::Missing) {
            (
                self.default.clone(),
                SourceVersion::new(b"missing".to_vec()),
            )
        } else {
            let decode = Arc::clone(&self.decode);
            let (value, digest) = tokio::task::spawn_blocking(move || {
                let value = decode(&bytes)?;
                let digest = Sha256::digest(&bytes).to_vec();
                Ok::<_, LoadError>((value, digest))
            })
            .await
            .map_err(|error| LoadError::new(format!("configuration decoder stopped: {error}")))??;
            (value, SourceVersion::new(digest))
        };
        let base = self
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Ok(Loaded {
            source_version,
            value,
            origin: ConfigOrigin::rooted(base),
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

fn io_error(action: &str, error: std::io::Error) -> LoadError {
    LoadError::new(format!("{action}: {error}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FileIdentity {
    Missing,
    Present {
        len: u64,
        modified: Option<SystemTime>,
        #[cfg(unix)]
        device: u64,
        #[cfg(unix)]
        inode: u64,
    },
}

impl FileIdentity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self::Present {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        }
    }

    fn len(&self) -> u64 {
        match self {
            Self::Missing => 0,
            Self::Present { len, .. } => *len,
        }
    }
}

fn signature(path: &Path) -> u64 {
    use std::io::Read;

    let identity = std::fs::metadata(path)
        .map(|metadata| FileIdentity::of(&metadata))
        .unwrap_or(FileIdentity::Missing);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    identity.hash(&mut hasher);
    if identity.len() <= MAX_FILE_BYTES
        && let Ok(file) = std::fs::File::open(path)
    {
        let mut bytes = Vec::with_capacity(identity.len() as usize);
        let _ = file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes);
        bytes.hash(&mut hasher);
    }
    hasher.finish()
}

/// Compare the file's signature `every` so often until `stop` wakes us.
fn poll_path(
    path: PathBuf,
    changes: broadcast::Sender<LoaderEvent>,
    stop: UnixStream,
    every: Duration,
) {
    let mut last = signature(&path);
    while !stopped_within(&stop, every) {
        let now = signature(&path);
        if now != last {
            last = now;
            let _ = changes.send(LoaderEvent::Invalidated);
        }
    }
}

/// Wait up to `every` for the loader to close. A signal cuts the wait short,
/// which only brings one comparison forward.
fn stopped_within(stop: &UnixStream, every: Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: stop.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = every.as_millis().min(i32::MAX as u128) as i32;
    match unsafe { libc::poll(&mut fd, 1, timeout) } {
        0 => false,
        ready if ready > 0 => true,
        _ => {
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                std::thread::sleep(every);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::ConfigHub;

    pub(super) fn write(path: &Path, value: &str) {
        std::fs::write(
            path,
            format!(
                "version: 1\nselection:\n  provider: {{type: p, name: default}}\n  model: {value}\n"
            ),
        )
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn config_decoding_does_not_block_the_async_ui_executor() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("slow");
        std::fs::write(&path, b"value").unwrap();
        let decoding = Arc::new(AtomicBool::new(false));
        let inside = Arc::clone(&decoding);
        let loader = FileLoader::new(&path, (), move |_| {
            inside.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(200));
            Ok(())
        });
        let task_loader = Arc::clone(&loader);
        let started = std::time::Instant::now();
        let load = tokio::spawn(async move { task_loader.load().await });

        while !decoding.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "config decoder blocked the async executor"
        );
        load.await.unwrap().unwrap();
        loader.close().await;
    }

    #[tokio::test]
    async fn dropping_the_loader_stops_its_observer_on_early_exit() {
        let root = tempfile::tempdir().unwrap();
        let loader = FileLoader::yaml(root.path().join("config.yaml"));
        let observer = loader.watcher.lock().unwrap().take().unwrap();
        drop(loader);
        tokio::time::timeout(Duration::from_secs(2), observer)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn closing_wakes_the_observer_at_once() {
        let root = tempfile::tempdir().unwrap();
        let loader = FileLoader::yaml(root.path().join("config.yaml"));
        // Let the observer settle into its wait before asking it to stop.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), loader.close())
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    pub(super) fn invalidated(event: &LoaderEvent) -> bool {
        matches!(event, LoaderEvent::Invalidated)
    }

    #[test]
    fn without_inotify_the_file_is_compared_on_its_interval() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        write(&path, "one");
        let (changes, mut events) = broadcast::channel(64);
        let (stop, stopped) = UnixStream::pair().unwrap();
        let observed = path.clone();
        let observer = std::thread::spawn(move || {
            poll_path(observed, changes, stopped, Duration::from_millis(20))
        });
        // A write before the observer's first signature is its baseline, so
        // keep changing the file until a comparison notices.
        for round in 0.. {
            assert!(round < 50, "no comparison noticed a change");
            write(&path, &format!("two-{round}"));
            std::thread::sleep(Duration::from_millis(100));
            if std::iter::from_fn(|| events.try_recv().ok()).any(|e| invalidated(&e)) {
                break;
            }
        }
        stop.shutdown(std::net::Shutdown::Both).unwrap();
        observer.join().unwrap();
    }

    #[test]
    fn closing_wakes_a_comparison_interval_at_once() {
        let root = tempfile::tempdir().unwrap();
        let (changes, _events) = broadcast::channel(64);
        let (stop, stopped) = UnixStream::pair().unwrap();
        let path = root.path().join("config.yaml");
        let observer = std::thread::spawn(move || {
            poll_path(path, changes, stopped, Duration::from_secs(3600))
        });
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        drop(stop);
        observer.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn missing_is_default_and_settled_deletion_returns_to_default() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        let loader = FileLoader::yaml(&path);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        assert!(handle.current().value.selection.is_none());

        write(&path, "one");
        handle.settle().await.unwrap();
        assert_eq!(
            handle.current().value.selection.as_ref().unwrap().model,
            "one"
        );
        std::fs::remove_file(&path).unwrap();
        handle.settle().await.unwrap();
        assert!(handle.current().value.selection.is_none());

        hub.close().await;
        loader.close().await;
    }

    #[tokio::test]
    async fn an_atomic_rename_is_observed_through_the_parent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        write(&path, "one");
        let loader = FileLoader::yaml(&path);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let mut updates = handle.subscribe();

        let replacement = root.path().join("replacement");
        write(&replacement, "two");
        std::fs::rename(replacement, &path).unwrap();
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .expect("parent watcher missed atomic rename")
            .unwrap();
        assert_eq!(
            updates.borrow().value.selection.as_ref().unwrap().model,
            "two"
        );

        hub.close().await;
        loader.close().await;
    }

    #[tokio::test]
    async fn an_edit_in_place_and_a_deletion_are_observed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        write(&path, "one");
        let loader = FileLoader::yaml(&path);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let mut updates = handle.subscribe();

        // `write` rewrites the same inode with no rename; within 2 s, well
        // inside VERIFY, only the platform watcher can see it (inotify's
        // IN_CLOSE_WRITE on the directory, kqueue's watch of the file).
        write(&path, "two");
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .expect("watcher missed an edit in place")
            .unwrap();
        assert_eq!(
            updates.borrow().value.selection.as_ref().unwrap().model,
            "two"
        );

        std::fs::remove_file(&path).unwrap();
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .expect("watcher missed a deletion")
            .unwrap();
        assert!(updates.borrow().value.selection.is_none());

        hub.close().await;
        loader.close().await;
    }

    #[tokio::test]
    async fn malformed_content_keeps_the_last_good_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        write(&path, "one");
        let loader = FileLoader::yaml(&path);
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let mut diagnostics = handle.diagnostics();

        std::fs::write(&path, "version: [").unwrap();
        handle.settle().await.unwrap();
        assert_eq!(
            handle.current().value.selection.as_ref().unwrap().model,
            "one"
        );
        assert_eq!(
            diagnostics.recv().await.unwrap().kind,
            crate::DiagnosticKind::Load
        );

        hub.close().await;
        loader.close().await;
    }

    #[tokio::test]
    async fn a_moved_key_is_rejected_with_its_new_path_and_reload_can_recover() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(&path, "compaction: {strategy: chunked}\n").unwrap();
        let loader = FileLoader::yaml(&path);
        let hub = ConfigHub::start_validated(loader.clone(), crate::validate)
            .await
            .unwrap();
        let handle = hub.handle();
        let mut diagnostics = handle.diagnostics();

        std::fs::write(&path, "compaction: {engine: default}\n").unwrap();
        handle.settle().await.unwrap();
        assert_eq!(
            handle.current().value.compaction.strategy,
            bruh_core::compaction::StrategyName::Chunked
        );
        let diagnostic = diagnostics.try_recv().expect("moved key was not diagnosed");
        assert_eq!(diagnostic.kind, crate::DiagnosticKind::Load);
        assert!(diagnostic.summary.contains("compaction.engine"));
        assert!(diagnostic.summary.contains("compaction.strategy"));

        std::fs::write(&path, "compaction: {strategy: summary}\n").unwrap();
        handle.settle().await.unwrap();
        assert_eq!(
            handle.current().value.compaction.strategy,
            bruh_core::compaction::StrategyName::Summary
        );
        hub.close().await;
        loader.close().await;
    }

    #[tokio::test]
    async fn oversized_content_is_rejected_before_parsing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.yaml");
        std::fs::write(&path, vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        let loader = FileLoader::yaml(&path);
        let error = loader.load().await.unwrap_err().to_string();
        assert!(error.contains("larger"), "{error}");
        loader.close().await;
    }
}
