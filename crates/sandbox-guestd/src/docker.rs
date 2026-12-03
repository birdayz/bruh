//! A Docker engine inside a gVisor sandbox, prepared and started by PID 1
//! (`init --docker`), following gVisor's Docker-in-gVisor requirements:
//! a disk-backed store by default (explicit tmpfs opt-in), no full iptables
//! management by dockerd, legacy iptables for its embedded DNS, the interface's
//! MTU, IP forwarding and source NAT for nested containers set up by us.
//! Synchronous: init has no runtime.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CString, OsStr, OsString},
    fs::{self, DirBuilder},
    io::{Read, Write},
    net::Ipv4Addr,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub(crate) const SOCKET: &str = "/var/run/docker.sock";
pub(crate) const HOST: &str = "unix:///var/run/docker.sock";
const STORE: &str = "/var/lib/docker";
/// /run is incarnation-local and root-owned, unlike workload-owned /run/bruh.
const FIREWALL_BIN: &str = "/run/bruh-dockerd-bin";
const DEFAULT_MTU: u32 = 1500;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    /// Explicit ephemeral tmpfs size; `None` keeps the store on disk.
    pub(crate) storage_bytes: Option<u64>,
}

/// What `prepare` found out, for starting dockerd and `serve`.
#[derive(Debug)]
pub(crate) struct Engine {
    pub(crate) group: u32,
    pub(crate) command: Command,
}

/// Prepares the store, enables forwarding and NAT, and returns the dockerd
/// command. Runs as root before any child exists.
pub(crate) fn prepare(options: &Options) -> Result<Engine> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "init --docker must run as root"
    );
    fs::create_dir_all(STORE).context("create the Docker store")?;
    if let Some(data) = store_mount_data(options) {
        mount_tmpfs(STORE, &data).context("mount an explicitly RAM-backed Docker store")?;
    } else {
        fs::set_permissions(STORE, fs::Permissions::from_mode(0o711))?;
    }
    let firewall = legacy_program("iptables")?;
    let ipv6 = if find_program("ip6tables-legacy").is_some() || find_program("ip6tables").is_some()
    {
        Some(legacy_program("ip6tables")?)
    } else {
        None
    };
    let daemon_path = firewall_path(
        Path::new(FIREWALL_BIN),
        &firewall,
        ipv6.as_deref(),
        &std::env::var_os("PATH").unwrap_or_else(|| "/usr/sbin:/usr/bin:/sbin:/bin".into()),
    )?;
    std::fs::write("/proc/sys/net/ipv4/ip_forward", b"1").context("enable IP forwarding")?;
    let interface = default_interface().context("find the default network interface")?;
    let mtu = interface_mtu(&interface).unwrap_or_else(|error| {
        eprintln!("bruh-sandbox-guestd init: {error:#}; using MTU {DEFAULT_MTU}");
        DEFAULT_MTU
    });
    let address = interface_address(&interface).context("read the interface address")?;
    snat(&firewall, &interface, address)?;
    // Nothing but init runs yet, so any engine PID file is stale: one a
    // snapshot carried into a clone would make dockerd refuse to start.
    for stale in [
        "/var/run/docker.pid",
        "/var/run/docker/containerd/containerd.pid",
    ] {
        match std::fs::remove_file(stale) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("remove stale {stale}"));
            }
            _ => {}
        }
    }
    let group = group_id("docker").unwrap_or(WORKLOAD_GID);
    let mut command = Command::new("dockerd");
    command
        .args(["--iptables=false", "--ip6tables=false"])
        // Moby's embedded resolver still invokes generic `iptables` for its
        // per-container DNS DNAT rules even with --iptables=false.
        .env("PATH", daemon_path)
        .arg(format!("--mtu={mtu}"))
        .args(["-H", HOST, "--group"])
        .arg(group.to_string())
        .stdin(Stdio::null())
        // Engine logs go where init's go: the runtime's log.
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    Ok(Engine { group, command })
}

fn store_mount_data(options: &Options) -> Option<String> {
    options
        .storage_bytes
        .map(|bytes| format!("mode=0711,size={bytes}"))
}

/// Prefer the legacy binary. A generic name is safe only after checking its
/// backend: the pinned runtime does not enable experimental nftables support.
fn legacy_program(program: &str) -> Result<PathBuf> {
    legacy_program_on(program, &std::env::var_os("PATH").unwrap_or_default())
}

fn legacy_program_on(program: &str, search: &OsStr) -> Result<PathBuf> {
    if let Some(path) = find_program_on(&format!("{program}-legacy"), search) {
        return Ok(path);
    }
    let path = find_program_on(program, search).with_context(|| {
        format!("{program}-legacy is required for Docker networking; install legacy iptables")
    })?;
    let output = Command::new(&path)
        .arg("--version")
        .output()
        .with_context(|| format!("check {} backend", path.display()))?;
    ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("(legacy)"),
        "{} is not the legacy iptables backend; install {program}-legacy or select the legacy alternative (nft is unsupported)",
        path.display()
    );
    Ok(path)
}

fn find_program(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| find_program_on(program, &path))
}

fn find_program_on(program: &str, search: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(search)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        // Preserve the iptables basename: Debian's symlink targets are
        // multicall binaries whose behavior depends on argv[0].
        .and_then(|path| {
            if path.is_absolute() {
                Some(path)
            } else {
                std::env::current_dir().ok().map(|cwd| cwd.join(path))
            }
        })
}

/// Only dockerd inherits this prefix, not workloads. Refuse a pre-existing
/// directory rather than trusting image/workload-controlled symlinks.
fn firewall_path(
    directory: &Path,
    ipv4: &Path,
    ipv6: Option<&Path>,
    inherited: &OsStr,
) -> Result<OsString> {
    DirBuilder::new()
        .mode(0o700)
        .create(directory)
        .context("reserve private dockerd firewall directory")?;
    symlink(ipv4, directory.join("iptables"))?;
    if let Some(ipv6) = ipv6 {
        symlink(ipv6, directory.join("ip6tables"))?;
    }
    std::env::join_paths(
        std::iter::once(directory.to_owned()).chain(std::env::split_paths(inherited)),
    )
    .context("build dockerd legacy firewall PATH")
}

fn mount_tmpfs(target: &str, data: &str) -> std::io::Result<()> {
    let source = CString::new("tmpfs").unwrap();
    let target = CString::new(target).unwrap();
    let data = CString::new(data).unwrap();
    let flags = libc::MS_NOSUID | libc::MS_NODEV;
    if unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            source.as_ptr(),
            flags,
            data.as_ptr().cast(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The interface of the default IPv4 route (`/proc/net/route`), else the
/// first non-loopback interface (`/proc/net/dev`).
fn default_interface() -> Result<String> {
    if let Ok(routes) = std::fs::read_to_string("/proc/net/route")
        && let Some(interface) = parse_default_route(&routes)
    {
        return Ok(interface);
    }
    let devices = std::fs::read_to_string("/proc/net/dev")?;
    parse_first_device(&devices).context("no network interface besides lo")
}

pub(crate) fn parse_default_route(routes: &str) -> Option<String> {
    routes.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let interface = fields.next()?;
        (fields.next()? == "00000000").then(|| interface.to_owned())
    })
}

pub(crate) fn parse_first_device(devices: &str) -> Option<String> {
    devices.lines().skip(2).find_map(|line| {
        let name = line.split(':').next()?.trim();
        (!name.is_empty() && name != "lo").then(|| name.to_owned())
    })
}

fn ifreq(interface: &str) -> Result<libc::ifreq> {
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = interface.as_bytes();
    ensure!(
        name.len() < request.ifr_name.len(),
        "interface name too long"
    );
    for (slot, byte) in request.ifr_name.iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    Ok(request)
}

fn interface_ioctl(interface: &str, request: libc::Ioctl) -> Result<libc::ifreq> {
    let mut ifreq = ifreq(interface)?;
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    ensure!(socket >= 0, "socket: {}", std::io::Error::last_os_error());
    let result = unsafe { libc::ioctl(socket, request, &mut ifreq) };
    let error = std::io::Error::last_os_error();
    unsafe {
        libc::close(socket);
    }
    ensure!(result == 0, "ioctl on {interface}: {error}");
    Ok(ifreq)
}

fn interface_mtu(interface: &str) -> Result<u32> {
    let ifreq = interface_ioctl(interface, libc::SIOCGIFMTU as _)?;
    let mtu = unsafe { ifreq.ifr_ifru.ifru_mtu };
    ensure!(mtu > 0, "{interface} reports MTU {mtu}");
    Ok(mtu as u32)
}

/// The interface's first IPv4 address, from `getifaddrs` (netlink): gVisor's
/// netstack does not answer `SIOCGIFADDR`.
fn interface_address(interface: &str) -> Result<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    ensure!(
        unsafe { libc::getifaddrs(&mut list) } == 0,
        "getifaddrs: {}",
        std::io::Error::last_os_error()
    );
    let mut found = None;
    let mut entry = list;
    while !entry.is_null() {
        let current = unsafe { &*entry };
        entry = current.ifa_next;
        if current.ifa_addr.is_null() || current.ifa_name.is_null() {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(current.ifa_name) };
        let family = unsafe { (*current.ifa_addr).sa_family };
        if name.to_bytes() == interface.as_bytes() && family == libc::AF_INET as libc::sa_family_t {
            let address = unsafe { &*(current.ifa_addr as *const libc::sockaddr_in) };
            found = Some(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)));
            break;
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found.with_context(|| format!("{interface} has no IPv4 address"))
}

/// Source NAT for nested traffic leaving through `interface`. Keep manual
/// legacy rules: Moby's full firewall needs unsupported `addrtype` matching,
/// even though the pinned netstack now supports legacy MASQUERADE.
fn snat(tool: &Path, interface: &str, address: Ipv4Addr) -> Result<()> {
    for protocol in ["tcp", "udp"] {
        let status = Command::new(tool)
            .args([
                "-t",
                "nat",
                "-A",
                "POSTROUTING",
                "-o",
                interface,
                "-p",
                protocol,
            ])
            .args(["-j", "SNAT", "--to-source"])
            .arg(address.to_string())
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("run {}", tool.display()))?;
        ensure!(
            status.success(),
            "{} failed to add source NAT: {status}",
            tool.display()
        );
    }
    Ok(())
}

/// A group's ID from `/etc/group`.
fn group_id(name: &str) -> Option<u32> {
    parse_group(&std::fs::read_to_string("/etc/group").ok()?, name)
}

pub(crate) fn parse_group(groups: &str, name: &str) -> Option<u32> {
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then_some(())?;
        fields.nth(1)?.parse().ok()
    })
}

/// Whether the engine answers `GET /_ping` with 200.
pub(crate) fn answers(socket: &Path) -> bool {
    let attempt = || -> Result<bool> {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(b"GET /_ping HTTP/1.0\r\nHost: docker\r\n\r\n")?;
        let mut response = Vec::new();
        stream.take(4096).read_to_end(&mut response)?;
        Ok(response.starts_with(b"HTTP/1.0 200") || response.starts_with(b"HTTP/1.1 200"))
    };
    attempt().unwrap_or(false)
}

/// The workload user, whatever the image's `USER` says.
pub(crate) const WORKLOAD_UID: u32 = 1000;
pub(crate) const WORKLOAD_GID: u32 = 1000;

/// Runs in the forked child before exec: drop to the workload user with
/// exactly `groups` as supplementary groups. Async-signal-safe.
pub(crate) fn drop_privileges(groups: &[libc::gid_t]) -> std::io::Result<()> {
    unsafe {
        if libc::setgroups(groups.len(), groups.as_ptr()) != 0
            || libc::setgid(WORKLOAD_GID) != 0
            || libc::setuid(WORKLOAD_UID) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_defaults_to_disk_and_ram_requires_explicit_size() {
        assert_eq!(store_mount_data(&Options::default()), None);
        assert_eq!(
            store_mount_data(&Options {
                storage_bytes: Some(1 << 30)
            })
            .as_deref(),
            Some("mode=0711,size=1073741824")
        );
    }

    #[test]
    fn legacy_selection_preserves_multicall_names_and_refuses_nft_only() {
        let dir = tempfile::tempdir().unwrap();
        let generic = dir.path().join("iptables");
        let write_program = |path: &Path, output: &str| {
            // Write via a child process so a sibling test forking meanwhile
            // cannot inherit a write fd to this script and cause ETXTBSY.
            let body = format!("printf '%s\\n' '{output}'");
            let status = Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '#!/bin/sh\\n%s\\n' \"$2\" > \"$1\" && chmod 755 \"$1\"",
                    "sh",
                ])
                .arg(path)
                .arg(&body)
                .status()
                .unwrap();
            assert!(status.success());
        };
        assert!(legacy_program_on("iptables", dir.path().as_os_str()).is_err());
        write_program(&generic, "iptables v1.8.11 (nf_tables)");
        assert!(
            legacy_program_on("iptables", dir.path().as_os_str())
                .unwrap_err()
                .to_string()
                .contains("nft is unsupported")
        );
        write_program(&generic, "iptables v1.8.11 (legacy)");
        assert_eq!(
            legacy_program_on("iptables", dir.path().as_os_str()).unwrap(),
            generic
        );
        let multicall = dir.path().join("xtables-legacy-multi");
        write_program(&multicall, "legacy multicall");
        let legacy = dir.path().join("iptables-legacy");
        symlink(&multicall, &legacy).unwrap();
        // Returning the canonical multicall target would lose argv[0] and fail.
        assert_eq!(
            legacy_program_on("iptables", dir.path().as_os_str()).unwrap(),
            legacy
        );
    }

    #[test]
    fn daemon_path_selects_legacy_without_changing_workload_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("dockerd-bin");
        let inherited = OsStr::new("/usr/sbin:/usr/bin");
        let path = firewall_path(
            &bin,
            Path::new("/usr/sbin/iptables-legacy"),
            Some(Path::new("/usr/sbin/ip6tables-legacy")),
            inherited,
        )
        .unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [
                bin.clone(),
                PathBuf::from("/usr/sbin"),
                PathBuf::from("/usr/bin")
            ]
        );
        assert_eq!(
            fs::read_link(bin.join("iptables")).unwrap(),
            Path::new("/usr/sbin/iptables-legacy")
        );
        assert_eq!(
            fs::read_link(bin.join("ip6tables")).unwrap(),
            Path::new("/usr/sbin/ip6tables-legacy")
        );
        assert_eq!(fs::metadata(&bin).unwrap().permissions().mode() & 0o077, 0);
        assert!(firewall_path(&bin, Path::new("/untrusted"), None, inherited).is_err());
        assert_eq!(
            fs::read_link(bin.join("iptables")).unwrap(),
            Path::new("/usr/sbin/iptables-legacy")
        );
    }

    #[test]
    fn routes_devices_and_groups_parse() {
        let routes = "Iface\tDestination\tGateway\tFlags\n\
                      eth1\t0000A8C0\t00000000\t0001\n\
                      eth0\t00000000\t0101A8C0\t0003\n";
        assert_eq!(parse_default_route(routes).as_deref(), Some("eth0"));
        assert_eq!(parse_default_route("Iface\tDestination\n"), None);
        let devices = "Inter-|   Receive\n face |bytes\n    lo: 0 0\n  eth0: 1 2\n";
        assert_eq!(parse_first_device(devices).as_deref(), Some("eth0"));
        let groups = "root:x:0:\ndockerish:x:5:\ndocker:x:998:sandbox\n";
        assert_eq!(parse_group(groups, "docker"), Some(998));
        assert_eq!(parse_group(groups, "missing"), None);
    }

    #[test]
    fn loopback_address_and_mtu_are_found() {
        assert_eq!(interface_address("lo").unwrap(), Ipv4Addr::LOCALHOST);
        assert!(interface_mtu("lo").unwrap() > 0);
        assert!(interface_address("no-such-if0").is_err());
    }

    #[test]
    fn ping_needs_a_200() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("docker.sock");
        assert!(!answers(&socket));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for reply in [
                &b"HTTP/1.1 500 Nope\r\n\r\n"[..],
                b"HTTP/1.1 200 OK\r\n\r\nOK",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 64];
                let _ = stream.read(&mut request).unwrap();
                assert!(request.starts_with(b"GET /_ping "));
                stream.write_all(reply).unwrap();
            }
        });
        assert!(!answers(&socket));
        assert!(answers(&socket));
        server.join().unwrap();
    }
}
