//! One owned, event-driven observer. Notifications trigger discovery; they are
//! never treated as skill contents. The fallback checks cached metadata only.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use super::{Catalog, Config};

#[derive(Clone)]
pub(super) struct Plan {
    #[cfg(target_os = "linux")]
    roots: Vec<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    #[cfg(target_os = "linux")]
    scanned_dirs: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
}
impl Plan {
    pub fn new(config: &Config, catalog: &Catalog) -> Self {
        let mut roots = config.roots();
        roots.extend(
            roots
                .clone()
                .iter()
                .filter_map(|path| path.canonicalize().ok()),
        );
        let scanned_dirs: BTreeSet<_> = catalog
            .observed
            .iter()
            .filter(|p| p.is_dir())
            .cloned()
            .collect();
        let mut dirs = scanned_dirs.clone();
        for root in &roots {
            // Observe missing roots and replacement of an existing root itself.
            if let Some(parent) = root
                .parent()
                .and_then(|p| p.ancestors().find(|p| p.is_dir()))
            {
                dirs.insert(
                    parent
                        .canonicalize()
                        .unwrap_or_else(|_| parent.to_path_buf()),
                );
            }
            if root.is_dir() {
                dirs.insert(root.canonicalize().unwrap_or_else(|_| root.clone()));
            }
        }
        let files = catalog
            .observed
            .iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "SKILL.md"))
            .cloned()
            .collect();
        Self {
            #[cfg(target_os = "linux")]
            roots,
            dirs,
            #[cfg(target_os = "linux")]
            scanned_dirs,
            files,
        }
    }
    #[cfg(target_os = "linux")]
    fn relevant(&self, path: &std::path::Path, directory: bool) -> bool {
        self.files.contains(path)
            || self.roots.iter().any(|root| root.starts_with(path))
            || ((directory || path.file_name().is_some_and(|n| n == "SKILL.md"))
                && path
                    .parent()
                    .is_some_and(|parent| self.scanned_dirs.contains(parent)))
    }
    fn fingerprint(&self) -> Vec<Option<(SystemTime, u64, bool)>> {
        self.dirs
            .iter()
            .chain(&self.files)
            .map(|path| {
                let metadata = path.metadata().ok()?;
                Some((metadata.modified().ok()?, metadata.len(), metadata.is_dir()))
            })
            .collect()
    }
}

pub(super) struct Watcher {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    wake: Option<std::os::unix::net::UnixStream>,
}
impl Watcher {
    pub fn start(
        plan: Plan,
        mut reload: impl FnMut() -> Plan + Send + 'static,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        #[cfg(target_os = "linux")]
        {
            if let Ok(native) = Native::new() {
                let (wake, receiver) = std::os::unix::net::UnixStream::pair()?;
                let worker = std::thread::Builder::new()
                    .name("bruh-skills-watch".into())
                    .spawn(move || {
                        native.run(plan, receiver, worker_stop, &mut reload);
                    })?;
                return Ok(Self {
                    stop,
                    worker: Some(worker),
                    wake: Some(wake),
                });
            }
        }
        let worker = std::thread::Builder::new()
            .name("bruh-skills-watch".into())
            .spawn(move || {
                poll(plan, worker_stop, &mut reload);
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            #[cfg(target_os = "linux")]
            wake: None,
        })
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        if let Some(wake) = &self.wake {
            let _ = wake.shutdown(std::net::Shutdown::Both);
        }
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn poll(mut plan: Plan, stop: Arc<AtomicBool>, reload: &mut impl FnMut() -> Plan) {
    let mut fingerprint = plan.fingerprint();
    // Recheck after discovery/transport setup, even if nothing changes later.
    plan = reload();
    while !stop.load(Ordering::Acquire) {
        std::thread::park_timeout(Duration::from_secs(2));
        if stop.load(Ordering::Acquire) {
            break;
        }
        let next = plan.fingerprint();
        if next != fingerprint {
            plan = reload();
            fingerprint = plan.fingerprint();
        }
    }
}

#[cfg(target_os = "linux")]
struct Native(std::os::fd::OwnedFd);
#[cfg(target_os = "linux")]
impl Native {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }))
    }
    fn sync(
        &self,
        plan: &Plan,
        watches: &mut std::collections::BTreeMap<i32, BTreeSet<PathBuf>>,
    ) -> Option<bool> {
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        let mut empty = Vec::new();
        for (&wd, paths) in watches.iter_mut() {
            paths.retain(|path| plan.dirs.contains(path));
            if paths.is_empty() {
                empty.push(wd);
            }
        }
        for wd in empty {
            unsafe {
                libc::inotify_rm_watch(self.0.as_raw_fd(), wd);
            }
            watches.remove(&wd);
        }
        let existing: BTreeSet<_> = watches.values().flatten().cloned().collect();
        let mut added = false;
        for path in &plan.dirs {
            if existing.contains(path) {
                continue;
            }
            let path_bytes = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
            let mask = libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_FROM
                | libc::IN_MOVED_TO
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF;
            let wd =
                unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), path_bytes.as_ptr(), mask) };
            if wd < 0 {
                return None;
            }
            if !watches.contains_key(&wd) {
                added = true;
            }
            watches.entry(wd).or_default().insert(path.clone());
        }
        Some(added)
    }
    fn sync_loop(
        &self,
        plan: &mut Plan,
        watches: &mut std::collections::BTreeMap<i32, BTreeSet<PathBuf>>,
        stop: &AtomicBool,
        reload: &mut impl FnMut() -> Plan,
    ) -> Option<bool> {
        const MAX_RETRIES: usize = 64;
        for _ in 0..MAX_RETRIES {
            if stop.load(Ordering::Acquire) {
                return Some(false);
            }
            *plan = reload();
            match self.sync(plan, watches) {
                Some(true) => continue,
                Some(false) => return Some(true),
                None => return None,
            }
        }
        None
    }
    fn run(
        self,
        mut plan: Plan,
        wake: std::os::unix::net::UnixStream,
        stop: Arc<AtomicBool>,
        reload: &mut impl FnMut() -> Plan,
    ) {
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        use std::time::Instant;
        let mut watches = std::collections::BTreeMap::new();
        if self.sync(&plan, &mut watches).is_none() {
            return poll(plan, stop, reload);
        }
        // Recheck only when installing new watches, to close the discovery /
        // watch-install race without periodic scans of unchanged directories.
        match self.sync_loop(&mut plan, &mut watches, &stop, reload) {
            Some(true) => {}
            Some(false) => return,
            None => return poll(plan, stop, reload),
        }
        let mut quiet: Option<Instant> = None;
        let mut first: Option<Instant> = None;
        let mut buffer = [0u8; 16 * 1024];
        while !stop.load(Ordering::Acquire) {
            let timeout = quiet.map_or(-1, |until| {
                until
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32
            });
            let mut fds = [
                libc::pollfd {
                    fd: self.0.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
            if stop.load(Ordering::Acquire) || fds[1].revents != 0 {
                break;
            }
            if result < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return poll(plan, stop, reload);
            }
            if fds[0].revents != 0 {
                // Bound draining so sustained activity cannot starve a reload
                // or prevent the owner from shutting down the observer.
                for _ in 0..8 {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let count = unsafe {
                        libc::read(self.0.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
                    };
                    if count <= 0 {
                        break;
                    }
                    let mut offset = 0;
                    while offset + std::mem::size_of::<libc::inotify_event>() <= count as usize {
                        let event = unsafe {
                            std::ptr::read_unaligned(
                                buffer.as_ptr().add(offset).cast::<libc::inotify_event>(),
                            )
                        };
                        let start = offset + std::mem::size_of::<libc::inotify_event>();
                        let end = start.saturating_add(event.len as usize);
                        if end > count as usize {
                            break;
                        }
                        let name = &buffer[start..end];
                        let name = &name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())];
                        let relevant = event.mask & libc::IN_Q_OVERFLOW != 0
                            || watches.get(&event.wd).is_some_and(|parents| {
                                parents.iter().any(|parent| {
                                    let path = parent.join(std::ffi::OsStr::from_bytes(name));
                                    plan.relevant(
                                        &path,
                                        event.mask & libc::IN_ISDIR != 0 || name.is_empty(),
                                    )
                                })
                            });
                        if event.mask
                            & (libc::IN_IGNORED | libc::IN_MOVE_SELF | libc::IN_DELETE_SELF)
                            != 0
                        {
                            watches.remove(&event.wd);
                            if event.mask & libc::IN_IGNORED == 0 {
                                unsafe {
                                    libc::inotify_rm_watch(self.0.as_raw_fd(), event.wd);
                                }
                            }
                        }
                        if relevant {
                            let now = Instant::now();
                            let since = *first.get_or_insert(now);
                            quiet = Some(
                                (now + Duration::from_millis(100))
                                    .min(since + Duration::from_millis(500)),
                            );
                        }
                        offset = end;
                    }
                }
            }
            if quiet.is_some_and(|until| Instant::now() >= until) {
                match self.sync_loop(&mut plan, &mut watches, &stop, reload) {
                    Some(true) => {}
                    Some(false) => return,
                    None => return poll(plan, stop, reload),
                }
                quiet = None;
                first = None;
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn shared_inode_paths_do_not_busy_loop_native_sync() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let plan = Plan {
            roots: vec![target.clone(), alias.clone()],
            dirs: [target.clone(), alias.clone()].into_iter().collect(),
            scanned_dirs: BTreeSet::new(),
            files: BTreeSet::new(),
        };
        let native = Native::new().unwrap();
        let mut watches = BTreeMap::new();
        // First sync adds the shared watch descriptor once, recording both paths.
        assert_eq!(native.sync(&plan, &mut watches), Some(true));
        assert_eq!(watches.len(), 1);
        assert_eq!(watches.values().next().unwrap().len(), 2);
        // Second sync sees both paths already covered; must not report added=true.
        assert_eq!(native.sync(&plan, &mut watches), Some(false));

        // Removing one path keeps the wd alive for the remaining path.
        let one = Plan {
            roots: vec![target.clone()],
            dirs: [target.clone()].into_iter().collect(),
            scanned_dirs: BTreeSet::new(),
            files: BTreeSet::new(),
        };
        assert_eq!(native.sync(&one, &mut watches), Some(false));
        assert_eq!(watches.len(), 1);
        assert_eq!(
            watches.values().next().unwrap(),
            &[target].into_iter().collect::<BTreeSet<_>>()
        );

        // Removing all paths removes the watch descriptor.
        let empty = Plan {
            roots: Vec::new(),
            dirs: BTreeSet::new(),
            scanned_dirs: BTreeSet::new(),
            files: BTreeSet::new(),
        };
        assert_eq!(native.sync(&empty, &mut watches), Some(false));
        assert!(watches.is_empty());

        // Watcher loop settles after one recheck instead of spinning.
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = Watcher::start(plan.clone(), move || {
            let _ = tx.send(());
            plan.clone()
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(watcher);
    }
}
