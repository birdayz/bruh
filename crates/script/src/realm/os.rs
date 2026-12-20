//! The system queries behind `internalBinding('os')` (src/node_os.cc) and
//! `internalBinding('credentials')` (src/node_credentials.cc), ported from the
//! libuv functions Node calls (deps/uv/src/unix/core.c, linux.c). Every one
//! only reads: the host name, `uname`, /proc, the passwd and group databases,
//! the environment and the process's ids. Nothing here changes process state;
//! the JavaScript halves in `bindings/os.js` and `bindings/credentials.js`
//! refuse the setters.
//!
//! A failing query returns a libuv error code (`uv_errors`), which the
//! JavaScript half turns into the `ctx` object Node's
//! `CollectUVExceptionInfo` fills.
// The /proc parsers and address formatters serve only the Linux queries;
// elsewhere the queries report what libuv reports there, and they go unused.
#![cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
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
    set(&os, "loadavg", Function::new(ctx.clone(), loadavg)?)?;
    set(
        &os,
        "uptime",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| result(&ctx, uptime()))?,
    )?;
    set(&os, "totalmem", Function::new(ctx.clone(), total_memory)?)?;
    set(&os, "freemem", Function::new(ctx.clone(), free_memory)?)?;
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
fn io_code(error: std::io::Error) -> i32 {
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
fn scan_f64(text: &str) -> Option<f64> {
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

fn scan_u64(text: &str) -> Option<u64> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

/// Up to the first `max` bytes of a file, as libuv's `uv__slurp` reads it
/// into a fixed buffer.
fn slurp(path: &str, max: usize) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max as u64 - 1)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn sysinfo() -> Option<libc::sysinfo> {
    // SAFETY: sysinfo is plain data; the call fills it.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    (unsafe { libc::sysinfo(&mut info) } == 0).then_some(info)
}

/// `uv_loadavg`.
fn loadavg() -> Vec<f64> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Some(text) = slurp("/proc/loadavg", 128) {
            let values: Vec<f64> = text
                .split_whitespace()
                .take(3)
                .map_while(scan_f64)
                .collect();
            if values.len() == 3 {
                return values;
            }
        }
        match sysinfo() {
            Some(info) => info
                .loads
                .iter()
                .map(|&load| load as f64 / 65536.0)
                .collect(),
            None => vec![0.0; 3],
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    {
        let mut avg = [0f64; 3];
        // SAFETY: `avg` holds three doubles.
        unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
        avg.to_vec()
    }
    #[cfg(not(unix))]
    {
        vec![0.0; 3]
    }
}

/// `uv_uptime`.
fn uptime() -> Result<f64, i32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Some(uptime) = slurp("/proc/uptime", 128).as_deref().and_then(scan_f64) {
            return Ok(uptime);
        }
        // SAFETY: timespec is plain data; clock_gettime fills it.
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
            return Err(crate::realm::uv_errors::last());
        }
        Ok(now.tv_sec as f64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        Err(enosys())
    }
}

/// libuv's `uv__read_proc_meminfo`: the `what` line of /proc/meminfo, in bytes.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn meminfo(what: &str) -> u64 {
    let Some(text) = slurp("/proc/meminfo", 4096) else {
        return 0;
    };
    let Some(at) = text.find(what) else { return 0 };
    scan_u64(&text[at + what.len()..]).unwrap_or(0) * 1024
}

/// `uv_get_total_memory`.
fn total_memory() -> f64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        match meminfo("MemTotal:") {
            0 => sysinfo().map_or(0.0, |info| info.totalram as f64 * info.mem_unit as f64),
            bytes => bytes as f64,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        0.0
    }
}

/// `uv_get_free_memory`.
fn free_memory() -> f64 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        match meminfo("MemAvailable:") {
            0 => sysinfo().map_or(0.0, |info| info.freeram as f64 * info.mem_unit as f64),
            bytes => bytes as f64,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        0.0
    }
}

/// The line of /proc/cpuinfo naming a CPU's model, per architecture (linux.c).
#[cfg(target_arch = "powerpc64")]
const MODEL_MARKERS: [&str; 2] = ["cpu\t\t: ", ""];
#[cfg(target_arch = "arm")]
const MODEL_MARKERS: [&str; 2] = ["model name\t: ", "Processor\t: "];
#[cfg(target_arch = "aarch64")]
const MODEL_MARKERS: [&str; 2] = ["CPU part\t: ", ""];
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const MODEL_MARKERS: [&str; 2] = ["cpu model\t\t: ", ""];
#[cfg(target_arch = "loongarch64")]
const MODEL_MARKERS: [&str; 2] = ["cpu family\t\t: ", ""];
#[cfg(not(any(
    target_arch = "powerpc64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "loongarch64"
)))]
const MODEL_MARKERS: [&str; 2] = ["model name\t: ", ""];

/// arm64: CPU part codes and the model names libuv translates them to.
#[cfg(target_arch = "aarch64")]
const PARTS: &str = concat!(
    "0x811\nARM810\n",
    "0x920\nARM920\n",
    "0x922\nARM922\n",
    "0x926\nARM926\n",
    "0x940\nARM940\n",
    "0x946\nARM946\n",
    "0x966\nARM966\n",
    "0xa20\nARM1020\n",
    "0xa22\nARM1022\n",
    "0xa26\nARM1026\n",
    "0xb02\nARM11 MPCore\n",
    "0xb36\nARM1136\n",
    "0xb56\nARM1156\n",
    "0xb76\nARM1176\n",
    "0xc05\nCortex-A5\n",
    "0xc07\nCortex-A7\n",
    "0xc08\nCortex-A8\n",
    "0xc09\nCortex-A9\n",
    "0xc0d\nCortex-A17\n",
    "0xc0f\nCortex-A15\n",
    "0xc0e\nCortex-A17\n",
    "0xc14\nCortex-R4\n",
    "0xc15\nCortex-R5\n",
    "0xc17\nCortex-R7\n",
    "0xc18\nCortex-R8\n",
    "0xc20\nCortex-M0\n",
    "0xc21\nCortex-M1\n",
    "0xc23\nCortex-M3\n",
    "0xc24\nCortex-M4\n",
    "0xc27\nCortex-M7\n",
    "0xc60\nCortex-M0+\n",
    "0xd01\nCortex-A32\n",
    "0xd03\nCortex-A53\n",
    "0xd04\nCortex-A35\n",
    "0xd05\nCortex-A55\n",
    "0xd06\nCortex-A65\n",
    "0xd07\nCortex-A57\n",
    "0xd08\nCortex-A72\n",
    "0xd09\nCortex-A73\n",
    "0xd0a\nCortex-A75\n",
    "0xd0b\nCortex-A76\n",
    "0xd0c\nNeoverse-N1\n",
    "0xd0d\nCortex-A77\n",
    "0xd0e\nCortex-A76AE\n",
    "0xd13\nCortex-R52\n",
    "0xd20\nCortex-M23\n",
    "0xd21\nCortex-M33\n",
    "0xd41\nCortex-A78\n",
    "0xd42\nCortex-A78AE\n",
    "0xd4a\nNeoverse-E1\n",
    "0xd4b\nCortex-A78C\n",
    "0xd4f\nNeoverse-V2\n",
);
#[cfg(not(target_arch = "aarch64"))]
const PARTS: &str = "";

/// The model names /proc/cpuinfo gives each CPU number, by libuv's reading
/// (linux.c uv_cpu_info): up to eight distinct names in slots, slot 0
/// "unknown". The slot search stops one past the slot it matched, as
/// libuv's loop does, so every CPU gets the first model it found; that is
/// what Node reports, kept here.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn cpu_models(
    cpuinfo: &str,
    maxcpu: u32,
    model_of: &mut std::collections::BTreeMap<u32, usize>,
) -> Vec<String> {
    let mut models: Vec<String> = vec![String::new(); 8];
    models[0] = "unknown".to_string();
    let mut lines = cpuinfo.split_inclusive('\n');
    // fscanf(fp, "processor\t: %u\n", &cpu)
    'blocks: while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("processor") else {
            break;
        };
        let Some(rest) = rest.trim_start().strip_prefix(':') else {
            break;
        };
        let rest = rest.trim_start();
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let Ok(cpu) = rest[..digits].parse::<u32>() else {
            break;
        };
        let mut found_line = None;
        for line in lines.by_ref() {
            let marker = MODEL_MARKERS
                .iter()
                .filter(|marker| !marker.is_empty())
                .find(|marker| line.starts_with(**marker));
            if let Some(marker) = marker {
                found_line = Some(&line[marker.len()..]);
                break;
            }
        }
        let Some(p) = found_line else {
            continue 'blocks;
        };
        let mut p = &p[..p.find('\n').unwrap_or(p.len())];
        if !PARTS.is_empty() {
            let key = format!("{p}\n");
            p = match PARTS.find(&key) {
                Some(at) => {
                    let name = &PARTS[at + key.len()..];
                    &name[..name.find('\n').unwrap_or(name.len())]
                }
                None => "unknown",
            };
        }
        let mut slot = 0;
        let mut found = false;
        while !found && slot < models.len() {
            found = p.starts_with(models[slot].as_str());
            slot += 1;
        }
        if found && slot < models.len() {
            if models[slot].is_empty() {
                let mut end = p.len().min(63);
                while !p.is_char_boundary(end) {
                    end -= 1;
                }
                models[slot] = p[..end].to_string();
            }
            if cpu < maxcpu {
                model_of.insert(cpu, slot);
            }
        }
        // next: skip to the blank line ending this processor's block.
        for line in lines.by_ref() {
            if line == "\n" {
                break;
            }
        }
    }
    models
}

/// `uv_cpu_info`: each CPU's model, then its speed in MHz and its user, nice,
/// sys, idle and irq times in milliseconds.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn cpu_info() -> Result<Vec<(String, [f64; 6])>, i32> {
    Err(enosys())
}

/// `uv_cpu_info`: each CPU's model, then its speed in MHz and its user, nice,
/// sys, idle and irq times in milliseconds.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn cpu_info() -> Result<Vec<(String, [f64; 6])>, i32> {
    use std::collections::BTreeMap;
    let stat = std::fs::read_to_string("/proc/stat").map_err(io_code)?;
    let mut times: BTreeMap<u32, [u64; 5]> = BTreeMap::new();
    let mut maxcpu = 0;
    for line in stat.lines().skip(1) {
        let Some(rest) = line.strip_prefix("cpu") else {
            break;
        };
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let Ok(cpu) = rest[..digits].parse::<u32>() else {
            break;
        };
        let fields: Vec<u64> = rest[digits..]
            .split_whitespace()
            .take(6)
            .map_while(scan_u64)
            .collect();
        if fields.len() != 6 {
            break;
        }
        if cpu >= 8192 {
            continue;
        }
        // user nice sys idle (iowait skipped) irq
        times.insert(cpu, [fields[0], fields[1], fields[2], fields[3], fields[5]]);
        maxcpu = maxcpu.max(cpu + 1);
    }
    let mut model_of = BTreeMap::new();
    let models = match std::fs::read_to_string("/proc/cpuinfo") {
        Ok(cpuinfo) => cpu_models(&cpuinfo, maxcpu, &mut model_of),
        Err(_) => {
            let mut models = vec![String::new(); 8];
            models[0] = "unknown".to_string();
            models
        }
    };
    Ok(times
        .iter()
        .map(|(cpu, t)| {
            let freq = slurp(
                &format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"),
                64,
            )
            .as_deref()
            .and_then(scan_u64)
            .unwrap_or(0);
            let model = models[model_of.get(cpu).copied().unwrap_or(0)].clone();
            // sysconf(_SC_CLK_TCK) is 100 Hz, so ticks are 10 ms each.
            let ms = |ticks: u64| (10 * ticks) as f64;
            (
                model,
                [
                    (freq / 1000) as f64,
                    ms(t[0]),
                    ms(t[1]),
                    ms(t[2]),
                    ms(t[3]),
                    ms(t[4]),
                ],
            )
        })
        .collect())
}

/// GetCPUInfo: `[model, speed, user, nice, sys, idle, irq, ...]`, or
/// undefined when libuv fails (Node then reports no CPUs).
fn cpus<'js>(ctx: Ctx<'js>) -> rquickjs::Result<Option<Vec<Value<'js>>>> {
    use rquickjs::IntoJs;
    let Ok(list) = cpu_info() else {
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

/// `uv_interface_addresses` (linux.c): every address of an interface that is
/// up and running, with the hardware address of the link it belongs to.
/// Fails with the positive `errno`, as GetInterfaceAddresses reports it.
#[cfg(any(target_os = "linux", target_os = "android"))]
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
        .filter(|ent| up(ent) && family(ent) != libc::AF_PACKET)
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
    // Alias interfaces (`eth0:1`) share their link's physical address.
    for ent in entries
        .iter()
        .filter(|ent| up(ent) && family(ent) == libc::AF_PACKET)
    {
        let link = name_of(ent);
        // SAFETY: an AF_PACKET address is a sockaddr_ll.
        let sll = unsafe { &*(ent.ifa_addr as *const libc::sockaddr_ll) };
        for (interface, name) in list.iter_mut().zip(&names) {
            if name.starts_with(&link) && matches!(name.get(link.len()), None | Some(b':')) {
                interface.mac.copy_from_slice(&sll.sll_addr[..6]);
            }
        }
    }
    // SAFETY: `addrs` came from getifaddrs; no reference into it outlives this.
    unsafe { libc::freeifaddrs(addrs) };
    Ok(list)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn interface_list() -> Result<Vec<Interface>, i32> {
    Err(enosys())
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
