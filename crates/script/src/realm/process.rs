//! The queries behind `internalBinding('process_methods')`
//! (src/node_process_methods.cc), ported from the libuv functions Node calls
//! (`uv_hrtime`, `uv_getrusage`, `uv_resident_set_memory`) and from V8's heap
//! statistics, which here are QuickJS's memory usage. Every one only reads.
//! What would change bruh's own process (`umask(mask)`, `chdir`, `kill`,
//! `execve`, `dlopen`) is refused by `bindings/process_methods.js`; `exit`
//! ends the script, never the process.
use rquickjs::{Ctx, Function, Object};

/// Install `natives.process`. `origin` is when the script's realm started:
/// `process.uptime()` counts from it.
pub(crate) fn install<'js>(
    ctx: &Ctx<'js>,
    natives: &Object<'js>,
    origin: std::time::Instant,
) -> rquickjs::Result<()> {
    let process = Object::new(ctx.clone())?;
    process.set("hrtime", Function::new(ctx.clone(), hrtime)?)?;
    process.set(
        "uptime",
        Function::new(ctx.clone(), move || origin.elapsed().as_secs_f64())?,
    )?;
    process.set("rusage", Function::new(ctx.clone(), || rusage(false))?)?;
    process.set("threadRusage", Function::new(ctx.clone(), || rusage(true))?)?;
    process.set("rss", Function::new(ctx.clone(), rss)?)?;
    process.set("heap", Function::new(ctx.clone(), heap)?)?;
    process.set("umask", Function::new(ctx.clone(), umask)?)?;
    process.set("ppid", Function::new(ctx.clone(), ppid)?)?;
    process.set(
        "cwd",
        std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into()),
    )?;
    natives.set("process", process)?;
    let table = rquickjs::Array::new(ctx.clone())?;
    for (index, (name, code, message)) in crate::realm::uv_errors::table().into_iter().enumerate() {
        let entry = rquickjs::Array::new(ctx.clone())?;
        entry.set(0, name)?;
        entry.set(1, code)?;
        entry.set(2, message)?;
        table.set(index, entry)?;
    }
    natives.set("uvErrors", table)?;
    let ip = Object::new(ctx.clone())?;
    ip.set("canonicalize", Function::new(ctx.clone(), canonicalize_ip)?)?;
    ip.set("ipv6Bytes", Function::new(ctx.clone(), ipv6_bytes)?)?;
    natives.set("ip", ip)?;
    Ok(())
}

/// cares_wrap's CanonicalizeIP: `inet_pton` then `inet_ntop`, for IPv4 or
/// IPv6 text; nothing for anything else.
fn canonicalize_ip(text: String) -> Option<String> {
    if let Ok(v4) = text.parse::<std::net::Ipv4Addr>() {
        return Some(v4.to_string());
    }
    text.parse::<std::net::Ipv6Addr>()
        .ok()
        .map(|v6| v6.to_string())
}

/// cares_wrap's ConvertIpv6StringToBuffer: the 16 bytes of IPv6 text.
fn ipv6_bytes(text: String) -> Option<Vec<u8>> {
    text.parse::<std::net::Ipv6Addr>()
        .ok()
        .map(|v6| v6.octets().to_vec())
}

/// `uv_hrtime()` as `[seconds, nanoseconds]`: CLOCK_MONOTONIC.
fn hrtime() -> Vec<f64> {
    #[cfg(unix)]
    {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid timespec to write.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        vec![now.tv_sec as f64, now.tv_nsec as f64]
    }
    #[cfg(not(unix))]
    {
        let elapsed = start().elapsed();
        vec![elapsed.as_secs() as f64, f64::from(elapsed.subsec_nanos())]
    }
}

#[cfg(not(unix))]
fn start() -> std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}

/// `uv_os_getppid`.
fn ppid() -> i32 {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions.
        unsafe { libc::getppid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// `uv_getrusage` (or `uv_getrusage_thread`) in the order `ResourceUsage`
/// fills its array: user and system CPU time in microseconds, then the
/// remaining `rusage` fields. An error is `[-errno]`.
fn rusage(thread: bool) -> Vec<f64> {
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        let who = if thread {
            libc::RUSAGE_THREAD
        } else {
            libc::RUSAGE_SELF
        };
        #[cfg(not(target_os = "linux"))]
        let who = {
            let _ = thread;
            libc::RUSAGE_SELF
        };
        // SAFETY: an all-zero rusage is valid, and getrusage writes one.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(who, &mut usage) } != 0 {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL);
            return vec![f64::from(crate::realm::uv_errors::from_errno(errno))];
        }
        let micros = |t: libc::timeval| 1e6 * t.tv_sec as f64 + t.tv_usec as f64;
        vec![
            micros(usage.ru_utime),
            micros(usage.ru_stime),
            usage.ru_maxrss as f64,
            usage.ru_ixrss as f64,
            usage.ru_idrss as f64,
            usage.ru_isrss as f64,
            usage.ru_minflt as f64,
            usage.ru_majflt as f64,
            usage.ru_nswap as f64,
            usage.ru_inblock as f64,
            usage.ru_oublock as f64,
            usage.ru_msgsnd as f64,
            usage.ru_msgrcv as f64,
            usage.ru_nsignals as f64,
            usage.ru_nvcsw as f64,
            usage.ru_nivcsw as f64,
        ]
    }
    #[cfg(not(unix))]
    {
        let _ = thread;
        vec![0.0; 16]
    }
}

/// `uv_resident_set_memory`: the second field of /proc/self/statm in pages.
/// A libuv error code (negative) when it cannot be read.
fn rss() -> f64 {
    #[cfg(target_os = "linux")]
    {
        let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
            return f64::from(crate::realm::uv_errors::from_errno(libc::EINVAL));
        };
        let pages = statm
            .split_whitespace()
            .nth(1)
            .and_then(|n| n.parse::<f64>().ok())
            .unwrap_or(0.0);
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as f64;
        pages * page
    }
    #[cfg(not(target_os = "linux"))]
    {
        0.0
    }
}

/// V8's heap statistics as QuickJS knows them: `[total, used, external,
/// array buffers, limit]` in bytes. The script's heap limit stands in for the
/// memory constraint `uv_get_constrained_memory` reads from the cgroup: it is
/// what the script can use.
fn heap(ctx: Ctx<'_>) -> Vec<f64> {
    // SAFETY: the context is live for the call, and JS_ComputeMemoryUsage
    // only reads the runtime's accounting into `usage`.
    let usage = unsafe {
        let rt = rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
        let mut usage: rquickjs::qjs::JSMemoryUsage = std::mem::zeroed();
        rquickjs::qjs::JS_ComputeMemoryUsage(rt, &mut usage);
        usage
    };
    let limit = if usage.malloc_limit < 0 {
        0.0
    } else {
        usage.malloc_limit as f64
    };
    vec![
        usage.malloc_size as f64,
        usage.memory_used_size as f64,
        usage.binary_object_size as f64,
        usage.binary_object_size as f64,
        limit,
    ]
}

/// The process's file mode creation mask, read without changing it: the
/// `Umask:` line of /proc/self/status. `umask(2)` itself cannot read without
/// writing, and a write would race every thread of bruh.
fn umask() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("Umask:"))?;
        u32::from_str_radix(line.trim(), 8).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
