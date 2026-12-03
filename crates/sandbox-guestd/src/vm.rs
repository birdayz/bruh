//! PID 1 of a Firecracker microVM (hostd's README, "Firecracker runtime").
//!
//! **Stage 1** runs from the initramfs, as `/init`: it mounts the root drive
//! (the virtio-blk drive that is not the config drive), copies this binary to
//! a read-only tmpfs at `/opt/bruh`, moves the root and executes that copy as
//! **stage 2** (`vm-boot`), so `/proc/self/exe` names a real file again. Stage 2
//! mounts the API filesystems, reads the [`BootConfig`] from the config drive,
//! sets the hostname, network and DNS, starts the power port and runs the same
//! supervisor as under runsc (`init`). When it ends, every process is stopped,
//! the root synced and remounted read-only, and the VM rebooted, which ends
//! Firecracker (`reboot=k`).
//!
//! Every failure is reported on the console (hostd keeps its log) and ends
//! the VM the same way: hostd sees Firecracker exit before the guest port
//! answers.
mod memory;

use crate::init::{self, Listen};
use anyhow::{Context, Result, bail, ensure};
use bruh_sandbox_api::vm::{BootConfig, MAGIC, SHUTDOWN};
use std::{
    ffi::CString,
    fs,
    io::Read,
    net::Ipv4Addr,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) const STAGE2: &str = "vm-boot";
/// Where the guest daemon lives once the root has moved.
const GUESTD: &str = "/opt/bruh/bruh-sandbox-guestd";
const NEW_ROOT: &str = "/newroot";
/// How long the kernel may take to create the drives' device nodes.
const DEVICES: Duration = Duration::from_secs(5);
/// How long processes left at shutdown get between TERM and KILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// The initramfs's `/init`.
pub(super) fn stage1() -> ! {
    match switch_root() {
        Ok(never) => match never {},
        Err(error) => fail(error),
    }
}

/// `vm-boot`, executed by stage 1 as PID 1 in the root drive.
pub(super) fn stage2() -> ! {
    if std::process::id() != 1 {
        eprintln!("bruh-sandbox-guestd {STAGE2} must run as PID 1");
        std::process::exit(2);
    }
    let result = boot();
    match &result {
        Ok(status) => eprintln!("bruh-sandbox-guestd: guest exited: {status}"),
        Err(error) => eprintln!("bruh-sandbox-guestd: microVM boot failed: {error:#}"),
    }
    power_off()
}

fn fail(error: anyhow::Error) -> ! {
    eprintln!("bruh-sandbox-guestd: microVM boot failed: {error:#}");
    power_off()
}

/// One mount: `(source, target, filesystem type, flags, data)`.
type Mount = (
    &'static str,
    &'static str,
    &'static str,
    libc::c_ulong,
    &'static str,
);

const NOSUID: libc::c_ulong = libc::MS_NOSUID;
const NODEV: libc::c_ulong = libc::MS_NODEV;
const NOEXEC: libc::c_ulong = libc::MS_NOEXEC;

/// The API filesystems and ephemeral directories of the guest, in order.
/// `/run`, `/run/bruh` and `/tmp` are never part of the root drive, so they
/// never reach a checkpoint (as under runsc).
pub(crate) const MOUNTS: [Mount; 9] = [
    ("proc", "/proc", "proc", NOSUID | NODEV | NOEXEC, ""),
    ("sysfs", "/sys", "sysfs", NOSUID | NODEV | NOEXEC, ""),
    (
        "cgroup2",
        "/sys/fs/cgroup",
        "cgroup2",
        NOSUID | NODEV | NOEXEC,
        "nsdelegate",
    ),
    ("devtmpfs", "/dev", "devtmpfs", NOSUID, "mode=0755"),
    (
        "devpts",
        "/dev/pts",
        "devpts",
        NOSUID | NOEXEC,
        "gid=5,mode=0620,ptmxmode=0666",
    ),
    ("shm", "/dev/shm", "tmpfs", NOSUID | NODEV, "mode=1777"),
    ("tmpfs", "/run", "tmpfs", NOSUID | NODEV, "mode=0755"),
    (
        "tmpfs",
        "/run/bruh",
        "tmpfs",
        NOSUID | NODEV | NOEXEC,
        "uid=1000,gid=1000,mode=0700,size=16777216",
    ),
    ("tmpfs", "/tmp", "tmpfs", NOSUID | NODEV, "mode=1777"),
];

fn cstring(value: impl AsRef<std::ffi::OsStr>) -> Result<CString> {
    CString::new(value.as_ref().as_bytes()).context("NUL in a path")
}

fn mount(
    source: &str,
    target: impl AsRef<Path>,
    kind: Option<&str>,
    flags: libc::c_ulong,
    data: &str,
) -> Result<()> {
    let target = target.as_ref();
    let (source, path) = (cstring(source)?, cstring(target)?);
    let kind = kind.map(cstring).transpose()?;
    let data = cstring(data)?;
    let result = unsafe {
        libc::mount(
            source.as_ptr(),
            path.as_ptr(),
            kind.as_ref().map_or(std::ptr::null(), |k| k.as_ptr()),
            flags,
            if data.is_empty() {
                std::ptr::null()
            } else {
                data.as_ptr().cast()
            },
        )
    };
    ensure!(
        result == 0,
        "mount {} on {}: {}",
        source.to_string_lossy(),
        target.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// The virtio-blk drives (`/dev/vd*`), once the kernel created their nodes.
fn drives() -> Result<Vec<PathBuf>> {
    let deadline = Instant::now() + DEVICES;
    loop {
        let mut found: Vec<PathBuf> = fs::read_dir("/dev")?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.as_bytes();
                name.len() == 3 && name.starts_with(b"vd")
            })
            .map(|entry| entry.path())
            .collect();
        found.sort();
        if found.len() >= 2 || Instant::now() >= deadline {
            return Ok(found);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether a drive starts with the config drive's magic.
fn is_config(drive: &Path) -> Result<bool> {
    let mut head = vec![0; MAGIC.len()];
    let mut file = fs::File::open(drive).with_context(|| format!("open {}", drive.display()))?;
    match file.read_exact(&mut head) {
        Ok(()) => Ok(head == MAGIC),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error).with_context(|| format!("read {}", drive.display())),
    }
}

/// The root drive and the config drive.
pub(crate) fn classify(drives: &[(PathBuf, bool)]) -> Result<(PathBuf, PathBuf)> {
    let configs: Vec<&PathBuf> = drives.iter().filter(|d| d.1).map(|d| &d.0).collect();
    let roots: Vec<&PathBuf> = drives.iter().filter(|d| !d.1).map(|d| &d.0).collect();
    ensure!(
        configs.len() == 1 && roots.len() == 1,
        "expected one root and one config drive, found {} and {}",
        roots.len(),
        configs.len()
    );
    Ok((roots[0].clone(), configs[0].clone()))
}

fn find_drives() -> Result<(PathBuf, PathBuf)> {
    let mut classified = Vec::new();
    for drive in drives()? {
        let config = is_config(&drive)?;
        classified.push((drive, config));
    }
    classify(&classified)
}

fn switch_root() -> Result<std::convert::Infallible> {
    for directory in ["/dev", "/proc", NEW_ROOT] {
        fs::create_dir_all(directory)?;
    }
    mount("devtmpfs", "/dev", Some("devtmpfs"), NOSUID, "mode=0755")?;
    let (root, _) = find_drives()?;
    let root = root.to_str().context("drive name")?.to_owned();
    mount(&root, NEW_ROOT, Some("ext4"), 0, "").context("mount the root drive (an ext4 image)")?;
    let opt = Path::new(NEW_ROOT).join("opt/bruh");
    fs::create_dir_all(&opt)?;
    mount(
        "tmpfs",
        &opt,
        Some("tmpfs"),
        NOSUID | NODEV,
        "mode=0755,size=134217728",
    )?;
    let guestd = opt.join("bruh-sandbox-guestd");
    fs::copy("/init", &guestd).context("copy the guest daemon")?;
    fs::set_permissions(&guestd, fs::Permissions::from_mode(0o555))?;
    mount(
        "tmpfs",
        &opt,
        None,
        libc::MS_REMOUNT | libc::MS_RDONLY | NOSUID | NODEV,
        "",
    )?;
    // The initramfs's memory is only freed once nothing refers to it.
    let _ = fs::remove_file("/init");
    let detach = cstring("/dev")?;
    unsafe { libc::umount2(detach.as_ptr(), libc::MNT_DETACH) };
    std::env::set_current_dir(NEW_ROOT)?;
    mount(".", "/", None, libc::MS_MOVE, "")?;
    let dot = cstring(".")?;
    ensure!(
        unsafe { libc::chroot(dot.as_ptr()) } == 0,
        "chroot into the root drive: {}",
        std::io::Error::last_os_error()
    );
    std::env::set_current_dir("/")?;
    let error = std::process::Command::new(GUESTD).arg(STAGE2).exec();
    bail!("execute {GUESTD}: {error}")
}

fn boot() -> Result<std::process::ExitStatus> {
    for (source, target, kind, flags, data) in MOUNTS {
        fs::create_dir_all(target).with_context(|| format!("create {target}"))?;
        mount(source, target, Some(kind), flags, data)?;
    }
    // Shared, as systemd leaves it: container runtimes and kubelet expect
    // mount propagation from the root.
    mount("none", "/", None, libc::MS_REC | libc::MS_SHARED, "")?;
    for (name, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let _ = symlink(target, Path::new("/dev").join(name));
    }
    let (root, drive) = find_drives()?;
    if let Err(error) = grow_root(&root) {
        eprintln!("bruh-sandbox-guestd: {error:#}");
    }
    let mut bytes = Vec::new();
    fs::File::open(&drive)?
        .take(bruh_sandbox_api::vm::LIMIT as u64)
        .read_to_end(&mut bytes)
        .context("read the config drive")?;
    let config = BootConfig::decode(&bytes)?.context("the config drive has no boot config")?;
    configure(&config)?;
    let port = config.control_port;
    std::thread::spawn(move || control_port(port));
    std::thread::spawn(trimmer);
    let options = init::Options {
        listen: Listen::Vsock(config.guest_port),
        docker: config.docker.map(|bytes| crate::docker::Options {
            storage_bytes: (bytes > 0).then_some(bytes),
        }),
    };
    // `serve` signals readiness on a pipe, as under runsc; a thread relays
    // it to the host, which then needs no polling.
    let ready = match config.ready_port {
        0 => None,
        port => {
            let (reader, writer) = ready_pipe()?;
            std::thread::spawn(move || relay_ready(reader, port));
            Some(writer)
        }
    };
    init::run(options, ready)
}

fn ready_pipe() -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    ensure!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0,
        "readiness pipe: {}",
        std::io::Error::last_os_error()
    );
    Ok(unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    })
}

/// Waits for `serve`'s readiness byte and passes it to the host.
fn relay_ready(reader: std::os::fd::OwnedFd, port: u32) {
    use bruh_sandbox_api::vm::{HOST_CID, READY};
    block_signals();
    let mut byte = [0];
    if fs::File::from(reader).read(&mut byte).ok() != Some(1) || byte != READY {
        return;
    }
    let sent = bruh_sandbox_guestd::vsock::connect(HOST_CID, port)
        .and_then(|socket| std::io::Write::write_all(&mut fs::File::from(socket), READY));
    if let Err(error) = sent {
        eprintln!("bruh-sandbox-guestd: report readiness: {error}");
    }
}

fn configure(config: &BootConfig) -> Result<()> {
    let hostname = config.hostname.as_bytes();
    ensure!(
        unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) } == 0,
        "set the hostname: {}",
        std::io::Error::last_os_error()
    );
    interface_up("lo")?;
    // The hostname resolves (sudo, kubelet): the image's /etc/hosts plus
    // one line, generated in /run like the DNS settings.
    let image = fs::read_to_string("/etc/hosts").unwrap_or_default();
    fs::write(HOSTS, hosts(&image, &config.hostname))?;
    fs::set_permissions(HOSTS, fs::Permissions::from_mode(0o644))?;
    fs::write(HOSTS_IMAGE, image)?;
    bind_read_only(HOSTS, Path::new("/etc/hosts"))?;
    if let Some(network) = &config.network {
        apply_network(network)?;
        fs::write(RESOLV, &network.resolv_conf)?;
        fs::set_permissions(RESOLV, fs::Permissions::from_mode(0o644))?;
        bind_read_only(RESOLV, Path::new("/etc/resolv.conf"))?;
    }
    // Ctrl-Alt-Del (hostd's fallback stop) becomes SIGINT for init.
    unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_CAD_OFF) };
    for (resource, limit) in [(libc::RLIMIT_NOFILE, 1 << 20), (libc::RLIMIT_CORE, 0)] {
        let limit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        unsafe { libc::setrlimit(resource, &limit) };
    }
    // Init's environment is the workload's (init passes it to serve). One
    // thread runs yet.
    for (key, _) in std::env::vars_os() {
        unsafe { std::env::remove_var(key) };
    }
    for entry in &config.environment {
        if let Some((key, value)) = entry.split_once('=') {
            unsafe { std::env::set_var(key, value) };
        }
    }
    let _ = std::env::set_current_dir("/workspace");
    Ok(())
}

/// `eth0` as the incarnation needs it: its MAC (a restored guest still has
/// its source's), address, default route.
fn apply_network(network: &bruh_sandbox_api::vm::Network) -> Result<()> {
    let mac = network.mac_bytes()?;
    if hardware_address("eth0")? != mac {
        interface_down("eth0")?;
        set_hardware_address("eth0", mac)?;
    }
    address("eth0", network.address, network.prefix)?;
    interface_up("eth0")?;
    default_route(network.gateway)
}

const RESOLV: &str = "/run/resolv.conf";
/// How often the guest trims its root so the host can reclaim space.
const TRIM_INTERVAL: Duration = Duration::from_secs(600);

/// Blocks every signal in the calling thread, so a signal meant for init
/// stays pending for its `sigtimedwait`.
fn block_signals() {
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
    }
}

pub(crate) fn is_host_cid(cid: u32) -> bool {
    cid == bruh_sandbox_api::vm::HOST_CID
}

/// hostd's control port: one request line per connection, each on a thread
/// of its own (a held freeze must not block a shutdown).
fn control_port(port: u32) {
    use std::os::fd::AsRawFd;
    block_signals();
    let listener = match bruh_sandbox_guestd::vsock::bind(port, false) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("bruh-sandbox-guestd: control port {port}: {error}");
            return;
        }
    };
    serve_control_connections(|| {
        Some(bruh_sandbox_guestd::vsock::accept_with_cid(
            listener.as_raw_fd(),
            false,
        ))
    });
}

fn serve_control_connections(
    mut accept: impl FnMut() -> Option<std::io::Result<(std::os::fd::OwnedFd, u32)>>,
) {
    while let Some(accepted) = accept() {
        let Ok((connection, cid)) = accepted else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if !is_host_cid(cid) {
            continue;
        }
        std::thread::spawn(move || {
            block_signals();
            let mut stream = std::os::unix::net::UnixStream::from(connection);
            if let Err(error) = control(&mut stream) {
                eprintln!("bruh-sandbox-guestd: control: {error:#}");
                let _ =
                    std::io::Write::write_all(&mut stream, format!("error {error:#}\n").as_bytes());
            }
        });
    }
}

/// One line, at most [`bruh_sandbox_api::vm::LIMIT`] bytes.
fn read_line(stream: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0];
    while line.len() <= bruh_sandbox_api::vm::LIMIT {
        if stream.read(&mut byte)? == 0 {
            break;
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    Ok(line)
}

/// Reads a thaw line within an absolute `deadline`, capped at `THAW.len()`.
pub(crate) fn read_thaw(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let max = bruh_sandbox_api::vm::THAW.len();
    let mut line = Vec::with_capacity(max);
    while line.len() < max {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "freeze deadline exceeded",
            ));
        };
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "freeze deadline exceeded",
            ));
        }
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "freeze deadline exceeded",
            ));
        }
        let mut buf = [0u8; 8];
        let limit = (max - line.len()).min(buf.len());
        let n = match stream.read(&mut buf[..limit]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        line.extend_from_slice(&buf[..n]);
        if line.ends_with(b"\n") {
            break;
        }
    }
    Ok(line)
}

fn control(stream: &mut std::os::unix::net::UnixStream) -> Result<()> {
    use bruh_sandbox_api::vm::{FREEZE, FREEZE_LIMIT, FROZEN, OK, RECONFIGURE, THAW, THAWED};
    use std::io::Write;
    let line = read_line(stream)?;
    if line == SHUTDOWN {
        unsafe { libc::kill(1, libc::SIGTERM) };
    } else if line == FREEZE {
        let root = fs::File::open("/")?;
        unsafe { libc::sync() };
        root_ioctl(&root, FIFREEZE, "freeze /")?;
        // From here on the root thaws on every path: a thaw request, the
        // connection closing or failing, or the total deadline.
        let deadline = Instant::now() + FREEZE_LIMIT;
        let _ = stream.write_all(FROZEN);
        let request = read_thaw(stream, deadline);
        root_ioctl(&root, FITHAW, "thaw /")?;
        if request.as_deref().ok() == Some(THAW) {
            stream.write_all(THAWED)?;
        } else {
            eprintln!("bruh-sandbox-guestd: thawed / without a request");
        }
    } else if let Some(nonce) = line.strip_prefix(bruh_sandbox_api::vm::MEMORY_STATS) {
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(&memory::reply(nonce)?)?;
    } else if let Some(json) = line.strip_prefix(RECONFIGURE) {
        reconfigure(&BootConfig::from_json(json)?)?;
        stream.write_all(OK)?;
    } else {
        bail!(
            "unknown control request {:?}",
            String::from_utf8_lossy(&line)
        );
    }
    Ok(())
}

/// A restored guest becomes the incarnation hostd started: hostname, MAC,
/// address, route, DNS.
fn reconfigure(config: &BootConfig) -> Result<()> {
    if config.realtime_ns > 0 {
        let now = libc::timespec {
            tv_sec: (config.realtime_ns / 1_000_000_000) as _,
            tv_nsec: (config.realtime_ns % 1_000_000_000) as _,
        };
        ensure!(
            unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &now) } == 0,
            "set the clock: {}",
            std::io::Error::last_os_error()
        );
    }
    let hostname = config.hostname.as_bytes();
    ensure!(
        unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) } == 0,
        "set the hostname: {}",
        std::io::Error::last_os_error()
    );
    let image = fs::read_to_string(HOSTS_IMAGE).context("read the image's hosts file")?;
    rewrite_bound_file(HOSTS, &hosts(&image, &config.hostname))?;
    if let Some(network) = &config.network {
        apply_network(network)?;
        rewrite_bound_file(RESOLV, &network.resolv_conf)?;
    }
    Ok(())
}

/// Rewrite in place: /etc/hosts and /etc/resolv.conf bind these inodes,
/// so replacing a file by rename would leave the old contents mounted.
fn rewrite_bound_file(path: impl AsRef<Path>, contents: &str) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(contents.as_bytes())
}

const HOSTS: &str = "/run/hosts";
/// The image's own /etc/hosts, kept for a reconfigure.
const HOSTS_IMAGE: &str = "/run/hosts.image";

/// The image's hosts file, without lines for loopback names we write, and
/// `hostname` on 127.0.1.1 (the Debian convention).
pub(crate) fn hosts(image: &str, hostname: &str) -> String {
    let mut hosts =
        String::from("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
    hosts.push_str(&format!("127.0.1.1\t{hostname}\n"));
    for line in image.lines() {
        let first = line.split_whitespace().next().unwrap_or_default();
        if matches!(first, "127.0.0.1" | "::1" | "127.0.1.1") {
            continue;
        }
        hosts.push_str(line);
        hosts.push('\n');
    }
    hosts
}

/// Binds `source` read-only over `target`, the only write to the root drive
/// being its mount point: a symlink there (often into an absent
/// /run/systemd) becomes an empty file.
fn bind_read_only(source: &str, target: &Path) -> Result<()> {
    fs::create_dir_all(target.parent().context("target has no parent")?)?;
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            fs::remove_file(target)?;
            fs::write(target, b"")?;
        }
        Err(_) => fs::write(target, b"")?,
    }
    mount(source, target, None, libc::MS_BIND, "")?;
    mount(
        "none",
        target,
        None,
        libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY | NOSUID | NODEV | NOEXEC,
        "",
    )
}

use std::io::Write as _;

// <linux/fs.h>, <linux/ext4.h>, <linux/fs.h> block ioctls.
const FIFREEZE: libc::Ioctl = 0xC004_5877u32 as libc::Ioctl;
const FITHAW: libc::Ioctl = 0xC004_5878u32 as libc::Ioctl;
const FITRIM: libc::Ioctl = 0xC018_5879u32 as libc::Ioctl;
const EXT4_IOC_RESIZE_FS: libc::Ioctl = 0x4008_6610u32 as libc::Ioctl;
const BLKGETSIZE64: libc::Ioctl = 0x8008_1272u32 as libc::Ioctl;

fn root_ioctl(root: &fs::File, request: libc::Ioctl, what: &str) -> Result<()> {
    use std::os::fd::AsRawFd;
    ensure!(
        unsafe { libc::ioctl(root.as_raw_fd(), request, 0) } == 0,
        "{what}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// `fstrim /`: discards every free range, which Firecracker punches out of
/// the host's image.
fn trim_root() -> Result<()> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Range {
        start: u64,
        len: u64,
        minlen: u64,
    }
    let mut range = Range {
        start: 0,
        len: u64::MAX,
        minlen: 0,
    };
    let root = fs::File::open("/")?;
    ensure!(
        unsafe { libc::ioctl(root.as_raw_fd(), FITRIM, &mut range as *mut Range) } == 0,
        "trim /: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn trimmer() {
    block_signals();
    loop {
        std::thread::sleep(TRIM_INTERVAL);
        if let Err(error) = trim_root() {
            eprintln!("bruh-sandbox-guestd: {error:#}");
        }
    }
}

/// Grows `/` to its drive, which hostd may have extended (sparsely) since
/// the filesystem was made; equal sizes are a no-op.
fn grow_root(drive: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    let device = fs::File::open(drive)?;
    let mut bytes: u64 = 0;
    ensure!(
        unsafe { libc::ioctl(device.as_raw_fd(), BLKGETSIZE64, &mut bytes as *mut u64) } == 0,
        "size of {}: {}",
        drive.display(),
        std::io::Error::last_os_error()
    );
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    let root = fs::File::open("/")?;
    ensure!(
        unsafe { libc::fstatfs(root.as_raw_fd(), &mut status) } == 0,
        "statfs /: {}",
        std::io::Error::last_os_error()
    );
    let block = status.f_bsize as u64;
    ensure!(block > 0, "statfs / reports no block size");
    let mut blocks = bytes / block;
    ensure!(
        unsafe {
            libc::ioctl(
                root.as_raw_fd(),
                EXT4_IOC_RESIZE_FS,
                &mut blocks as *mut u64,
            )
        } == 0,
        "grow / to {bytes} bytes: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn socket() -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    ensure!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

fn ifreq(name: &str) -> Result<libc::ifreq> {
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    ensure!(name.len() < libc::IFNAMSIZ, "interface name too long");
    for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
    Ok(request)
}

fn ioctl(request: libc::Ioctl, argument: *mut libc::c_void, what: &str) -> Result<()> {
    use std::os::fd::AsRawFd;
    let socket = socket()?;
    ensure!(
        unsafe { libc::ioctl(socket.as_raw_fd(), request, argument) } == 0,
        "{what}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

pub(crate) fn sockaddr(address: Ipv4Addr) -> libc::sockaddr {
    let inet = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(address).to_be(),
        },
        sin_zero: [0; 8],
    };
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(inet) }
}

pub(crate) fn netmask(prefix: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0))
}

fn interface_down(name: &str) -> Result<()> {
    let mut request = ifreq(name)?;
    ioctl(
        libc::SIOCGIFFLAGS as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("read {name}'s flags"),
    )?;
    unsafe {
        request.ifr_ifru.ifru_flags &= !(libc::IFF_UP as libc::c_short);
    }
    ioctl(
        libc::SIOCSIFFLAGS as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("bring {name} down"),
    )
}

fn hardware_address(name: &str) -> Result<[u8; 6]> {
    let mut request = ifreq(name)?;
    ioctl(
        libc::SIOCGIFHWADDR as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("read {name}'s MAC"),
    )?;
    let data = unsafe { request.ifr_ifru.ifru_hwaddr.sa_data };
    let mut mac = [0; 6];
    for (byte, value) in mac.iter_mut().zip(data) {
        *byte = value as u8;
    }
    Ok(mac)
}

fn set_hardware_address(name: &str, mac: [u8; 6]) -> Result<()> {
    let mut request = ifreq(name)?;
    let mut address: libc::sockaddr = unsafe { std::mem::zeroed() };
    address.sa_family = libc::ARPHRD_ETHER;
    for (slot, byte) in address.sa_data.iter_mut().zip(mac) {
        *slot = byte as libc::c_char;
    }
    request.ifr_ifru.ifru_hwaddr = address;
    ioctl(
        libc::SIOCSIFHWADDR as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("set {name}'s MAC"),
    )
}

fn interface_up(name: &str) -> Result<()> {
    let mut request = ifreq(name)?;
    ioctl(
        libc::SIOCGIFFLAGS as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("read {name}'s flags"),
    )?;
    unsafe {
        request.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
    }
    ioctl(
        libc::SIOCSIFFLAGS as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("bring {name} up"),
    )
}

fn address(name: &str, address: Ipv4Addr, prefix: u8) -> Result<()> {
    let mut request = ifreq(name)?;
    request.ifr_ifru.ifru_addr = sockaddr(address);
    ioctl(
        libc::SIOCSIFADDR as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("set {name}'s address"),
    )?;
    let mut request = ifreq(name)?;
    request.ifr_ifru.ifru_netmask = sockaddr(netmask(prefix));
    ioctl(
        libc::SIOCSIFNETMASK as _,
        (&mut request as *mut libc::ifreq).cast(),
        &format!("set {name}'s netmask"),
    )
}

/// Adds the default route; one already there (a restored guest's) is kept.
fn default_route(gateway: Ipv4Addr) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
    route.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = sockaddr(gateway);
    route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    let socket = socket()?;
    let added = unsafe {
        libc::ioctl(
            socket.as_raw_fd(),
            libc::SIOCADDRT as _,
            &mut route as *mut libc::rtentry,
        )
    };
    let error = std::io::Error::last_os_error();
    ensure!(
        added == 0 || error.raw_os_error() == Some(libc::EEXIST),
        "add the default route: {error}"
    );
    Ok(())
}

/// Stops every process, flushes the root and reboots, which ends the VM.
fn power_off() -> ! {
    unsafe { libc::kill(-1, libc::SIGTERM) };
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while Instant::now() < deadline && reap_all() {
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc::kill(-1, libc::SIGKILL) };
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while Instant::now() < deadline && reap_all() {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Space the guest freed goes back to the host before the checkpoint.
    let _ = trim_root();
    unsafe {
        libc::sync();
        let root = c"/";
        libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            libc::MS_REMOUNT | libc::MS_RDONLY,
            std::ptr::null(),
        );
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
    // Only if the reboot failed: PID 1 exiting panics the kernel, and
    // `panic=1` reboots it.
    std::process::exit(1)
}

/// Reaps exited children; whether any child remains.
fn reap_all() -> bool {
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            continue;
        }
        return pid == 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_the_drive_without_a_config() {
        let drive = |name: &str, config| (PathBuf::from(format!("/dev/{name}")), config);
        assert_eq!(
            classify(&[drive("vda", false), drive("vdb", true)]).unwrap(),
            ("/dev/vda".into(), "/dev/vdb".into())
        );
        assert_eq!(
            classify(&[drive("vda", true), drive("vdb", false)]).unwrap(),
            ("/dev/vdb".into(), "/dev/vda".into())
        );
        assert!(classify(&[drive("vda", false)]).is_err());
        assert!(classify(&[drive("vda", true), drive("vdb", true)]).is_err());
        assert!(classify(&[drive("vda", false), drive("vdb", false)]).is_err());
    }

    #[test]
    fn a_drive_is_a_config_drive_by_its_magic() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let config_bytes = BootConfig {
            hostname: "bruh-x".into(),
            environment: vec![],
            network: None,
            docker: None,
            guest_port: 1024,
            control_port: 1025,
            realtime_ns: 0,
            ready_port: 0,
        }
        .encode()
        .unwrap();
        fs::write(&config, config_bytes).unwrap();
        let root = dir.path().join("root");
        fs::write(&root, [0u8; 4096]).unwrap();
        let short = dir.path().join("short");
        fs::write(&short, b"BRUH").unwrap();
        assert!(is_config(&config).unwrap());
        assert!(!is_config(&root).unwrap());
        assert!(!is_config(&short).unwrap());
    }

    #[test]
    fn ephemeral_directories_are_mounted_and_api_filesystems_come_first() {
        let targets: Vec<&str> = MOUNTS.iter().map(|m| m.1).collect();
        for path in ["/run", "/run/bruh", "/tmp", "/dev/shm"] {
            let mount = MOUNTS.iter().find(|m| m.1 == path).unwrap();
            assert_eq!(mount.2, "tmpfs", "{path}");
        }
        // Parents before children.
        for (index, target) in targets.iter().enumerate() {
            for later in &targets[index + 1..] {
                assert!(!target.starts_with(later), "{later} mounted after {target}");
            }
        }
        let bruh = MOUNTS.iter().find(|m| m.1 == "/run/bruh").unwrap();
        assert!(bruh.4.contains("uid=1000") && bruh.4.contains("mode=0700"));
    }

    #[test]
    fn the_hostname_resolves_and_the_images_hosts_are_kept() {
        let image = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost\n127.0.1.1\told\n10.0.0.5 db\n# note\n";
        assert_eq!(
            hosts(image, "bruh-x"),
            "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n127.0.1.1\tbruh-x\n10.0.0.5 db\n# note\n"
        );
        assert!(hosts("", "bruh-y").contains("127.0.1.1\tbruh-y\n"));
    }

    #[test]
    fn clone_hosts_replace_the_identity_without_replacing_the_bound_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        let image = "127.0.1.1 image-host\n10.0.0.5 db\n# image entry\n";
        fs::write(&path, hosts(image, "bruh-long-source-identity")).unwrap();
        // An open descriptor, like a bind mount, keeps the original inode.
        let mut bound = fs::File::open(&path).unwrap();
        let inode = bound.metadata().unwrap().ino();
        rewrite_bound_file(&path, &hosts(image, "bruh-clone")).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        let mut contents = String::new();
        bound.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, hosts(image, "bruh-clone"));
        assert!(!contents.contains("source-identity"));
        assert!(!contents.contains("image-host"));
        assert!(contents.contains("10.0.0.5 db\n# image entry\n"));
        assert!(rewrite_bound_file(dir.path().join("missing"), "").is_err());
    }

    #[test]
    fn dns_reconfiguration_truncates_the_original_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolv.conf");
        fs::write(&path, "nameserver 192.0.2.1\nsearch source.example\n").unwrap();
        let mut bound = fs::File::open(&path).unwrap();
        rewrite_bound_file(&path, "nameserver 192.0.2.2\n").unwrap();
        let mut contents = String::new();
        bound.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "nameserver 192.0.2.2\n");
    }

    #[test]
    fn netmasks_and_addresses_are_encoded_for_the_kernel() {
        assert_eq!(netmask(16), Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(netmask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(netmask(30), Ipv4Addr::new(255, 255, 255, 252));
        let raw = sockaddr(Ipv4Addr::new(10, 88, 0, 2));
        assert_eq!(raw.sa_family, libc::AF_INET as libc::sa_family_t);
        let inet: libc::sockaddr_in = unsafe { std::mem::transmute(raw) };
        assert_eq!(
            inet.sin_addr.s_addr,
            u32::from_be_bytes([10, 88, 0, 2]).to_be()
        );
    }

    #[test]
    fn control_port_only_accepts_host_cid() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let nonce = "0123456789abcdef0123456789abcdef";
        let request = [bruh_sandbox_api::vm::MEMORY_STATS, nonce.as_bytes(), b"\n"].concat();
        let cids = [
            libc::VMADDR_CID_LOCAL,
            libc::VMADDR_CID_ANY,
            0,
            3,
            bruh_sandbox_api::vm::HOST_CID,
        ];
        let mut clients = Vec::new();
        let mut server_conns = Vec::new();
        for cid in cids {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(&request).unwrap();
            clients.push((cid, client));
            server_conns.push(Some(Ok((OwnedFd::from(server), cid))));
        }
        let host_entry = server_conns.pop().unwrap();
        server_conns.push(Some(Err(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset,
        ))));
        server_conns.push(host_entry);

        let mut iter = server_conns.into_iter();
        serve_control_connections(|| iter.next().flatten());

        for (cid, mut client) in clients {
            let mut reply = String::new();
            let read = client.read_to_string(&mut reply);
            if cid == bruh_sandbox_api::vm::HOST_CID {
                read.unwrap();
                assert!(
                    reply.contains(nonce),
                    "expected memory-stats reply for host CID, got {reply:?}"
                );
            } else {
                match read {
                    Ok(_) => assert!(
                        reply.is_empty(),
                        "non-host CID {cid} should receive no reply, got {reply:?}"
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                        assert!(reply.is_empty());
                    }
                    Err(error) => panic!("unexpected read error for non-host CID {cid}: {error}"),
                }
            }
        }
    }

    #[test]
    fn thaw_read_enforces_a_total_deadline_and_length_cap() {
        use bruh_sandbox_api::vm::THAW;
        use std::os::unix::net::UnixStream;

        let (mut peer, mut guest) = UnixStream::pair().unwrap();
        peer.write_all(THAW).unwrap();
        assert_eq!(
            read_thaw(&mut guest, Instant::now() + Duration::from_secs(1)).unwrap(),
            THAW
        );

        let (mut peer, mut guest) = UnixStream::pair().unwrap();
        peer.write_all(b"abcdef").unwrap();
        let line = read_thaw(&mut guest, Instant::now() + Duration::from_secs(1)).unwrap();
        assert_eq!(line.len(), THAW.len());
        assert_ne!(line, THAW);

        let (mut peer, mut guest) = UnixStream::pair().unwrap();
        let sender = std::thread::spawn(move || {
            for &byte in THAW {
                if peer.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
        });
        let started = Instant::now();
        let error = read_thaw(&mut guest, started + Duration::from_millis(90)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(guest);
        sender.join().unwrap();
    }
}
