//! The system queries behind `internalBinding('os')` (src/node_os.cc) and
//! `internalBinding('credentials')` (src/node_credentials.cc), ported from the
//! libuv functions Node calls (deps/uv/src/unix/core.c, linux.c, darwin.c;
//! what each platform answers differently is in `realm::sys`). Every one
//! only reads: the host name, `uname`, /proc or sysctl, the passwd and group
//! databases, the environment and the process's ids. Nothing here changes
//! process state; the JavaScript halves in `bindings/os.js` and
//! `bindings/credentials.js` refuse the setters.
//!
//! A failing query returns a libuv error code (`uv_errors`), which the
//! JavaScript half turns into the `ctx` object Node's
//! `CollectUVExceptionInfo` fills.
// The /proc parsers serve only the Linux queries (and `sys::linux`); on
// macOS they go unused.
#![cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
use crate::realm::sys;
use rquickjs::{Ctx, Function, Object, Value};

/// Install `natives.os` and `natives.credentials`.
pub(crate) fn install<'js>(
    ctx: &Ctx<'js>,
    natives: &Object<'js>,
    scratchpad: Option<String>,
) -> rquickjs::Result<()> {
    let os = Object::new(ctx.clone())?;
    let set = |object: &Object<'js>, name: &str, f: Function<'js>| object.set(name, f);
    set(
        &os,
        "errName",
        Function::new(ctx.clone(), crate::realm::uv_errors::name)?,
    )?;
    set(
        &os,
        "errMessage",
        Function::new(ctx.clone(), crate::realm::uv_errors::message)?,
    )?;
    set(
        &os,
        "errCode",
        Function::new(ctx.clone(), crate::realm::uv_errors::code)?,
    )?;
    set(
        &os,
        "hostname",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| result(&ctx, hostname()))?,
    )?;
    set(
        &os,
        "uname",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| result(&ctx, uname()))?,
    )?;
    set(&os, "loadavg", Function::new(ctx.clone(), sys::loadavg)?)?;
    set(
        &os,
        "uptime",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| result(&ctx, sys::uptime()))?,
    )?;
    set(
        &os,
        "totalmem",
        Function::new(ctx.clone(), sys::total_memory)?,
    )?;
    set(
        &os,
        "freemem",
        Function::new(ctx.clone(), sys::free_memory)?,
    )?;
    set(&os, "cpus", Function::new(ctx.clone(), cpus)?)?;
    set(&os, "interfaces", Function::new(ctx.clone(), interfaces)?)?;
    let scratch = scratchpad.clone();
    set(
        &os,
        "getenv",
        Function::new(ctx.clone(), move |key: String| {
            getenv(key, scratch.as_deref())
        })?,
    )?;
    set(&os, "passwd", Function::new(ctx.clone(), passwd)?)?;
    set(
        &os,
        "getpriority",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, pid: i32| {
            result(&ctx, getpriority(pid))
        })?,
    )?;
    set(
        &os,
        "parallelism",
        Function::new(ctx.clone(), available_parallelism)?,
    )?;
    os.set("isBigEndian", cfg!(target_endian = "big"))?;
    natives.set("os", os)?;

    let credentials = Object::new(ctx.clone())?;
    set(
        &credentials,
        "getenv",
        Function::new(ctx.clone(), move |key: String| {
            getenv(key, scratchpad.as_deref())
        })?,
    )?;
    set(
        &credentials,
        "restricted",
        Function::new(ctx.clone(), restricted)?,
    )?;
    set(&credentials, "ids", Function::new(ctx.clone(), ids)?)?;
    set(
        &credentials,
        "getgroups",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| result(&ctx, getgroups()))?,
    )?;
    set(
        &credentials,
        "uidByName",
        Function::new(ctx.clone(), uid_by_name)?,
    )?;
    set(
        &credentials,
        "gidByName",
        Function::new(ctx.clone(), gid_by_name)?,
    )?;
    set(
        &credentials,
        "nameByUid",
        Function::new(ctx.clone(), name_by_uid)?,
    )?;
    set(
        &credentials,
        "errnoName",
        Function::new(ctx.clone(), errno_name)?,
    )?;
    set(
        &credentials,
        "strerror",
        Function::new(ctx.clone(), strerror)?,
    )?;
    credentials.set("posix", cfg!(unix))?;
    natives.set("credentials", credentials)?;
    Ok(())
}

/// `[0, value]` on success, `[code]` on failure.
fn result<'js, T: rquickjs::IntoJs<'js>>(
    ctx: &Ctx<'js>,
    outcome: Result<T, i32>,
) -> rquickjs::Result<Vec<Value<'js>>> {
    use rquickjs::IntoJs;
    Ok(match outcome {
        Ok(value) => vec![0.into_js(ctx)?, value.into_js(ctx)?],
        Err(code) => vec![code.into_js(ctx)?],
    })
}

/// The libuv code of an I/O error.
pub(super) fn io_code(error: std::io::Error) -> i32 {
    crate::realm::uv_errors::from_errno(error.raw_os_error().unwrap_or(libc_eio()))
}

fn libc_eio() -> i32 {
    #[cfg(unix)]
    {
        libc::EIO
    }
    #[cfg(not(unix))]
    {
        5
    }
}

/// libuv's `UV_ENOSYS` where a query has no port for this platform.
fn enosys() -> i32 {
    #[cfg(unix)]
    {
        -libc::ENOSYS
    }
    #[cfg(not(unix))]
    {
        -4054
    }
}

/// A NUL-terminated C buffer as a Rust string, invalid UTF-8 replaced.
#[cfg(unix)]
fn c_string(bytes: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = bytes
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `uv_os_gethostname`.
fn hostname() -> Result<String, i32> {
    #[cfg(unix)]
    {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) } != 0 {
            return Err(crate::realm::uv_errors::last());
        }
        buf[buf.len() - 1] = 0;
        Ok(c_string(&buf))
    }
    #[cfg(not(unix))]
    {
        Err(enosys())
    }
}

/// `uv_os_uname`: `[sysname, version, release, machine]`, Node's order.
fn uname() -> Result<Vec<String>, i32> {
    #[cfg(unix)]
    {
        // SAFETY: utsname is plain data; uname fills it.
        let mut info: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut info) } == -1 {
            return Err(crate::realm::uv_errors::last());
        }
        Ok(vec![
            c_string(&info.sysname),
            c_string(&info.version),
            c_string(&info.release),
            c_string(&info.machine),
        ])
    }
    #[cfg(not(unix))]
    {
        Err(enosys())
    }
}

/// The leading number of `text` after whitespace, as `sscanf("%lf")` reads it.
pub(super) fn scan_f64(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let end = text
        .char_indices()
        .find(|&(i, c)| {
            !(c.is_ascii_digit()
                || c == '.'
                || ((c == '-' || c == '+') && i == 0)
                || c == 'e'
                || c == 'E')
        })
        .map_or(text.len(), |(i, _)| i);
    text[..end].parse().ok()
}

/// The leading integer of `text` after whitespace, as `sscanf("%lld")` reads it.
fn scan_i64(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let end = text
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || ((c == '-' || c == '+') && i == 0)))
        .map_or(text.len(), |(i, _)| i);
    text[..end].parse().ok()
}

pub(super) fn scan_u64(text: &str) -> Option<u64> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

/// Up to the first `max` bytes of a file, as libuv's `uv__slurp` reads it
/// into a fixed buffer.
pub(super) fn slurp(path: &str, max: usize) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max as u64 - 1)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// GetCPUInfo: `[model, speed, user, nice, sys, idle, irq, ...]`, or
/// undefined when libuv fails (Node then reports no CPUs).
fn cpus<'js>(ctx: Ctx<'js>) -> rquickjs::Result<Option<Vec<Value<'js>>>> {
    use rquickjs::IntoJs;
    let Ok(list) = sys::cpu_info() else {
        return Ok(None);
    };
    let mut flat = Vec::with_capacity(list.len() * 7);
    for (model, numbers) in list {
        flat.push(model.into_js(&ctx)?);
        for number in numbers {
            flat.push(number.into_js(&ctx)?);
        }
    }
    Ok(Some(flat))
}

/// One `uv_interface_address_t`.
struct Interface {
    name: String,
    address: String,
    netmask: String,
    family: &'static str,
    mac: [u8; 6],
    internal: bool,
    scopeid: Option<u32>,
}

/// libuv's inet_ntop4.
fn ntop4(bytes: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])
}

/// libuv's inet_ntop6 (src/inet.c, from BIND): the longest run of at least
/// two zero words becomes `::`, and an IPv4-compatible or -mapped address
/// ends in dotted quad form.
pub(crate) fn ntop6(src: [u8; 16]) -> String {
    let mut words = [0u32; 8];
    for (i, byte) in src.iter().enumerate() {
        words[i / 2] |= (*byte as u32) << ((1 - (i % 2)) << 3);
    }
    let (mut best_base, mut best_len) = (-1i32, 0i32);
    let (mut cur_base, mut cur_len) = (-1i32, 0i32);
    for (i, word) in words.iter().enumerate() {
        if *word == 0 {
            if cur_base == -1 {
                (cur_base, cur_len) = (i as i32, 1);
            } else {
                cur_len += 1;
            }
        } else if cur_base != -1 {
            if best_base == -1 || cur_len > best_len {
                (best_base, best_len) = (cur_base, cur_len);
            }
            cur_base = -1;
        }
    }
    if cur_base != -1 && (best_base == -1 || cur_len > best_len) {
        (best_base, best_len) = (cur_base, cur_len);
    }
    if best_base != -1 && best_len < 2 {
        best_base = -1;
    }
    let mut out = String::new();
    for i in 0..8i32 {
        if best_base != -1 && i >= best_base && i < best_base + best_len {
            if i == best_base {
                out.push(':');
            }
            continue;
        }
        if i != 0 {
            out.push(':');
        }
        if i == 6
            && best_base == 0
            && (best_len == 6
                || (best_len == 7 && words[7] != 0x0001)
                || (best_len == 5 && words[5] == 0xffff))
        {
            out.push_str(&ntop4([src[12], src[13], src[14], src[15]]));
            return out;
        }
        out.push_str(&format!("{:x}", words[i as usize]));
    }
    if best_base != -1 && best_base + best_len == 8 {
        out.push(':');
    }
    out
}

/// `uv_interface_addresses` (linux.c, bsd-ifaddrs.c): every address of an
/// interface that is up and running, with the hardware address of the link it
/// belongs to (`sys::link_address`). Fails with the positive `errno`, as
/// GetInterfaceAddresses reports it.
fn interface_list() -> Result<Vec<Interface>, i32> {
    use std::ffi::CStr;
    let mut addrs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates the list; freed below.
    if unsafe { libc::getifaddrs(&mut addrs) } != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    let mut entries = Vec::new();
    let mut ent = addrs;
    while !ent.is_null() {
        // SAFETY: `ent` is a live node of the list getifaddrs returned.
        entries.push(unsafe { &*ent });
        ent = unsafe { (*ent).ifa_next };
    }
    let up = |ent: &libc::ifaddrs| {
        let flags = ent.ifa_flags as libc::c_int;
        flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0 && !ent.ifa_addr.is_null()
    };
    // SAFETY: checked non-null by `up`.
    let family = |ent: &libc::ifaddrs| unsafe { (*ent.ifa_addr).sa_family } as libc::c_int;
    let name_of = |ent: &libc::ifaddrs| unsafe { CStr::from_ptr(ent.ifa_name) }.to_bytes().to_vec();
    let mut list = Vec::new();
    let mut names = Vec::new();
    for ent in entries
        .iter()
        .filter(|ent| up(ent) && sys::link_address(ent).is_none())
    {
        let netmask = |v6: bool| -> Option<Vec<u8>> {
            if ent.ifa_netmask.is_null() {
                return None;
            }
            // SAFETY: a non-null netmask is a sockaddr of its own family.
            unsafe {
                if (*ent.ifa_netmask).sa_family as libc::c_int == libc::AF_INET6 {
                    v6.then(|| {
                        (*(ent.ifa_netmask as *const libc::sockaddr_in6))
                            .sin6_addr
                            .s6_addr
                            .to_vec()
                    })
                } else {
                    (!v6).then(|| {
                        (*(ent.ifa_netmask as *const libc::sockaddr_in))
                            .sin_addr
                            .s_addr
                            .to_ne_bytes()
                            .to_vec()
                    })
                }
            }
        };
        let (address, netmask, family_name, scopeid) = match family(ent) {
            libc::AF_INET => {
                // SAFETY: an AF_INET address is a sockaddr_in.
                let sin = unsafe { &*(ent.ifa_addr as *const libc::sockaddr_in) };
                let mask = netmask(false).unwrap_or_else(|| vec![0; 4]);
                (
                    ntop4(sin.sin_addr.s_addr.to_ne_bytes()),
                    ntop4([mask[0], mask[1], mask[2], mask[3]]),
                    "IPv4",
                    None,
                )
            }
            libc::AF_INET6 => {
                // SAFETY: an AF_INET6 address is a sockaddr_in6.
                let sin6 = unsafe { &*(ent.ifa_addr as *const libc::sockaddr_in6) };
                let mut mask = [0u8; 16];
                if let Some(bytes) = netmask(true) {
                    mask.copy_from_slice(&bytes);
                }
                (
                    ntop6(sin6.sin6_addr.s6_addr),
                    ntop6(mask),
                    "IPv6",
                    Some(sin6.sin6_scope_id),
                )
            }
            _ => (
                "<unknown sa family>".to_string(),
                String::new(),
                "unknown",
                None,
            ),
        };
        let name = name_of(ent);
        list.push(Interface {
            name: String::from_utf8_lossy(&name).into_owned(),
            address,
            netmask,
            family: family_name,
            mac: [0; 6],
            internal: ent.ifa_flags as libc::c_int & libc::IFF_LOOPBACK != 0,
            scopeid,
        });
        names.push(name);
    }
    for ent in entries.iter().filter(|ent| up(ent)) {
        let Some(mac) = sys::link_address(ent) else {
            continue;
        };
        let link = name_of(ent);
        for (interface, name) in list.iter_mut().zip(&names) {
            if sys::same_link(name, &link) {
                interface.mac = mac;
            }
        }
    }
    // SAFETY: `addrs` came from getifaddrs; no reference into it outlives this.
    unsafe { libc::freeifaddrs(addrs) };
    Ok(list)
}

/// GetInterfaceAddresses: `[0, [name, address, netmask, family, mac,
/// internal, scopeid, ...]]`, `[code]` on failure, `[]` for ENOSYS (no
/// interfaces and no error).
fn interfaces<'js>(ctx: Ctx<'js>) -> rquickjs::Result<Vec<Value<'js>>> {
    use rquickjs::IntoJs;
    let list = match interface_list() {
        Ok(list) => list,
        Err(code) if code == enosys() => return Ok(Vec::new()),
        Err(code) => return Ok(vec![code.into_js(&ctx)?]),
    };
    let mut flat = Vec::with_capacity(list.len() * 7);
    for interface in list {
        let mac = interface
            .mac
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":");
        flat.push(interface.name.into_js(&ctx)?);
        flat.push(interface.address.into_js(&ctx)?);
        flat.push(interface.netmask.into_js(&ctx)?);
        flat.push(interface.family.into_js(&ctx)?);
        flat.push(mac.into_js(&ctx)?);
        flat.push(interface.internal.into_js(&ctx)?);
        flat.push(interface.scopeid.map_or(-1i64, i64::from).into_js(&ctx)?);
    }
    let array = rquickjs::Array::new(ctx.clone())?;
    for (i, value) in flat.into_iter().enumerate() {
        array.set(i, value)?;
    }
    Ok(vec![0.into_js(&ctx)?, array.into_value()])
}

/// The real environment's `key`, as `getenv` reads it. The name ends at its
/// first NUL, as the C string Node passes does; a name `getenv` cannot hold
/// (empty, or with `=`) is unset.
fn getenv(key: String, scratchpad: Option<&str>) -> Option<String> {
    let key = key.split('\0').next().unwrap_or_default();
    if key.is_empty() || key.contains('=') {
        return None;
    }
    if key == bruh_core::process::SCRATCH_ENV {
        return scratchpad.map(str::to_owned);
    }
    std::env::var_os(key).map(|value| value.to_string_lossy().into_owned())
}

/// libuv's `uv__getpwuid_r` for the effective uid: `{uid, gid, username,
/// homedir, shell}`, each string also as its raw bytes under `raw`.
fn passwd<'js>(ctx: Ctx<'js>) -> rquickjs::Result<Vec<Value<'js>>> {
    use rquickjs::IntoJs;
    #[cfg(unix)]
    {
        // SAFETY: geteuid cannot fail.
        let uid = unsafe { libc::geteuid() };
        let entry = match passwd_entry(uid) {
            Ok(entry) => entry,
            Err(code) => return Ok(vec![code.into_js(&ctx)?]),
        };
        let user = Object::new(ctx.clone())?;
        let raw = Object::new(ctx.clone())?;
        user.set("uid", entry.uid)?;
        user.set("gid", entry.gid)?;
        for (key, bytes) in [
            ("username", entry.name),
            ("homedir", entry.dir),
            ("shell", entry.shell),
        ] {
            user.set(key, String::from_utf8_lossy(&bytes).into_owned())?;
            raw.set(key, bytes)?;
        }
        user.set("raw", raw)?;
        Ok(vec![0.into_js(&ctx)?, user.into_value()])
    }
    #[cfg(not(unix))]
    {
        Ok(vec![enosys().into_js(&ctx)?])
    }
}

#[cfg(unix)]
struct PasswdEntry {
    uid: u32,
    gid: u32,
    name: Vec<u8>,
    dir: Vec<u8>,
    shell: Vec<u8>,
}

/// getpwuid_r, growing the buffer from 2000 bytes on ERANGE as libuv does.
#[cfg(unix)]
fn passwd_entry(uid: libc::uid_t) -> Result<PasswdEntry, i32> {
    use std::ffi::CStr;
    let mut size = 2000;
    loop {
        let mut buf = vec![0 as libc::c_char; size];
        // SAFETY: passwd is plain data; getpwuid_r fills it with pointers into `buf`.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let r = loop {
            let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), size, &mut found) };
            if r != libc::EINTR {
                break r;
            }
        };
        if r == libc::ERANGE {
            size *= 2;
            continue;
        }
        if r != 0 {
            return Err(-r);
        }
        if found.is_null() {
            return Err(-libc::ENOENT);
        }
        let bytes = |p: *const libc::c_char| {
            if p.is_null() {
                Vec::new()
            } else {
                // SAFETY: a non-null field is a C string in `buf`.
                unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
            }
        };
        return Ok(PasswdEntry {
            uid: pw.pw_uid,
            gid: pw.pw_gid,
            name: bytes(pw.pw_name),
            dir: bytes(pw.pw_dir),
            shell: bytes(pw.pw_shell),
        });
    }
}

/// `uv_os_getpriority`.
fn getpriority(pid: i32) -> Result<i32, i32> {
    #[cfg(unix)]
    {
        set_errno(0);
        // SAFETY: getpriority has no memory effects.
        let r = unsafe { libc::getpriority(libc::PRIO_PROCESS as _, pid as libc::id_t) };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if r == -1 && errno != 0 {
            return Err(-errno);
        }
        Ok(r)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Err(enosys())
    }
}

#[cfg(unix)]
fn set_errno(value: i32) {
    // SAFETY: the thread's errno location is always valid.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = value;
    }
    #[cfg(target_vendor = "apple")]
    unsafe {
        *libc::__error() = value;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    let _ = value;
}

/// `uv_available_parallelism`: the CPUs this process may run on, capped by a
/// cgroup CPU quota, at least 1.
fn available_parallelism() -> u32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut rc: i64 = -1;
        // SAFETY: cpu_set_t is plain data; sched_getaffinity fills it.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) }
            == 0
        {
            // SAFETY: `set` is an initialised cpu_set_t.
            rc = unsafe { libc::CPU_COUNT(&set) } as i64;
        }
        if rc < 0 {
            // SAFETY: sysconf has no memory effects.
            rc = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) } as i64;
        }
        if let Some(quota) = constrained_cpu()
            && quota > 0
            && quota < rc
        {
            rc = quota;
        }
        rc.max(1) as u32
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
    }
}

/// libuv's `uv__get_constrained_cpu`: the CPU quota of this process's cgroup.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn constrained_cpu() -> Option<i64> {
    let cgroup = slurp("/proc/self/cgroup", 1024)?;
    if let Some(rest) = cgroup.strip_prefix("0::/") {
        // cgroup v2: walk from this cgroup up to the mount, reading cpu.max.
        // libuv keeps the last quota it reads, the outermost limit.
        const MOUNT: &str = "/sys/fs/cgroup";
        let trimmed = &rest[..rest.find('\n').unwrap_or(rest.len())];
        slurp(&format!("{MOUNT}/{trimmed}/cgroup.controllers"), 1024)?;
        let mut path = format!("{MOUNT}/{trimmed}");
        let mut quota = 0;
        while path.starts_with(MOUNT) {
            if let Some(max) = slurp(&format!("{path}/cpu.max"), 16)
                && !max.starts_with("max")
            {
                let mut fields = max.split_whitespace();
                if let (Some(limit), Some(period)) = (
                    fields.next().and_then(scan_i64),
                    fields.next().and_then(scan_i64),
                ) && period != 0
                {
                    quota = (limit / period).max(1);
                }
            }
            match path.rfind('/') {
                Some(at) if path != MOUNT => path.truncate(at),
                _ => break,
            }
        }
        Some(quota)
    } else {
        // cgroup v1: the cpu controller's cfs quota over its period.
        let at = cgroup.find(":cpu,")? + ":cpu,".len();
        let rest = &cgroup[at..];
        let controller = &rest[..rest.find('\n').unwrap_or(rest.len())];
        let quota = scan_i64(&slurp(
            &format!("/sys/fs/cgroup/{controller}/cpu.cfs_quota_us"),
            1024,
        )?)?;
        let period = scan_i64(&slurp(
            &format!("/sys/fs/cgroup/{controller}/cpu.cfs_period_us"),
            1024,
        )?)?;
        (period != 0).then(|| quota / period)
    }
}

/// SafeGetenv's refusal: a setuid/setgid or otherwise secure-mode process
/// does not read its environment (unless its only capability is
/// CAP_NET_BIND_SERVICE).
fn restricted() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: these id queries cannot fail.
        let differ =
            unsafe { libc::getuid() != libc::geteuid() || libc::getgid() != libc::getegid() };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: getauxval has no memory effects.
            let at_secure = unsafe { libc::getauxval(libc::AT_SECURE) } != 0;
            (at_secure && !has_only_net_bind_service()) || differ
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            differ
        }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether CAP_NET_BIND_SERVICE is this process's only permitted capability.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn has_only_net_bind_service() -> bool {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const VERSION_3: u32 = 0x2008_0522;
    const CAP_NET_BIND_SERVICE: u32 = 10;
    let mut header = Header {
        version: VERSION_3,
        pid: std::process::id() as i32,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: capget reads the header and fills two data structs.
    if unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) } != 0 {
        return false;
    }
    let index = (CAP_NET_BIND_SERVICE >> 5) as usize;
    data[index].permitted == 1 << (CAP_NET_BIND_SERVICE & 31) && data[1 - index].permitted == 0
}

/// `[uid, euid, gid, egid, suid, sgid]`.
fn ids() -> Vec<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let (mut r, mut e, mut s) = (0, 0, 0);
        let (mut rg, mut eg, mut sg) = (0, 0, 0);
        // SAFETY: each pointer is a valid out parameter.
        unsafe {
            libc::getresuid(&mut r, &mut e, &mut s);
            libc::getresgid(&mut rg, &mut eg, &mut sg);
        }
        vec![r, e, rg, eg, s, sg]
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    {
        // SAFETY: these id queries cannot fail.
        let (u, e, g, eg) = unsafe {
            (
                libc::getuid(),
                libc::geteuid(),
                libc::getgid(),
                libc::getegid(),
            )
        };
        vec![u, e, g, eg, e, eg]
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// GetGroups: the supplementary groups plus the effective gid, or the
/// positive errno getgroups failed with.
fn getgroups() -> Result<Vec<u32>, i32> {
    #[cfg(unix)]
    {
        let errno = || {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        };
        // SAFETY: a zero count only asks for the size.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count == -1 {
            return Err(errno());
        }
        let mut groups = vec![0 as libc::gid_t; count as usize];
        // SAFETY: `groups` holds `count` gids.
        let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if count == -1 {
            return Err(errno());
        }
        groups.truncate(count as usize);
        // SAFETY: getegid cannot fail.
        let egid = unsafe { libc::getegid() };
        if !groups.contains(&egid) {
            groups.push(egid);
        }
        Ok(groups)
    }
    #[cfg(not(unix))]
    {
        Err(enosys())
    }
}

/// A JavaScript string as the C string Node makes of it: up to its first NUL.
#[cfg(unix)]
fn c_name(name: &str) -> std::ffi::CString {
    std::ffi::CString::new(name.split('\0').next().unwrap_or_default()).unwrap_or_default()
}

/// node_credentials.cc uid_by_name: getpwnam_r with an 8 KiB buffer.
fn uid_by_name(name: String) -> Option<u32> {
    #[cfg(unix)]
    {
        let name = c_name(&name);
        let mut buf = vec![0 as libc::c_char; 8192];
        // SAFETY: plain data, filled by getpwnam_r with pointers into `buf`.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let r = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &mut pw,
                buf.as_mut_ptr(),
                buf.len(),
                &mut found,
            )
        };
        (r == 0 && !found.is_null()).then_some(pw.pw_uid)
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        None
    }
}

/// node_credentials.cc gid_by_name: getgrnam_r with an 8 KiB buffer.
fn gid_by_name(name: String) -> Option<u32> {
    #[cfg(unix)]
    {
        let name = c_name(&name);
        let mut buf = vec![0 as libc::c_char; 8192];
        // SAFETY: plain data, filled by getgrnam_r with pointers into `buf`.
        let mut gr: libc::group = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::group = std::ptr::null_mut();
        let r = unsafe {
            libc::getgrnam_r(
                name.as_ptr(),
                &mut gr,
                buf.as_mut_ptr(),
                buf.len(),
                &mut found,
            )
        };
        (r == 0 && !found.is_null()).then_some(gr.gr_gid)
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        None
    }
}

/// node_credentials.cc name_by_uid: getpwuid_r with an 8 KiB buffer.
fn name_by_uid(uid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = vec![0 as libc::c_char; 8192];
        // SAFETY: plain data, filled by getpwuid_r with pointers into `buf`.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let r = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
        if r != 0 || found.is_null() {
            return None;
        }
        // SAFETY: pw_name is a C string in `buf`.
        Some(
            unsafe { std::ffi::CStr::from_ptr(pw.pw_name) }
                .to_string_lossy()
                .into_owned(),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        None
    }
}

/// node::errors::errno_string: the name of a system errno, "" when unknown.
fn errno_name(errno: i32) -> String {
    crate::realm::constants::errno_name(errno)
        .unwrap_or_default()
        .to_string()
}

/// `strerror(errno)`.
fn strerror(errno: i32) -> String {
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    match text.rfind(" (os error ") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}
