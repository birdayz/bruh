//! Linux: /proc, sysinfo(2), cgroups' neighbours in /sys, and getifaddrs'
//! AF_PACKET entries, as libuv's linux.c reads them.
use crate::realm::os::{io_code, scan_f64, scan_u64, slurp};

fn sysinfo() -> Option<libc::sysinfo> {
    // SAFETY: sysinfo is plain data; the call fills it.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    (unsafe { libc::sysinfo(&mut info) } == 0).then_some(info)
}

/// `uv_loadavg`.
pub(crate) fn loadavg() -> Vec<f64> {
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

/// `uv_uptime`.
pub(crate) fn uptime() -> Result<f64, i32> {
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

/// libuv's `uv__read_proc_meminfo`: the `what` line of /proc/meminfo, in bytes.
fn meminfo(what: &str) -> u64 {
    let Some(text) = slurp("/proc/meminfo", 4096) else {
        return 0;
    };
    let Some(at) = text.find(what) else { return 0 };
    scan_u64(&text[at + what.len()..]).unwrap_or(0) * 1024
}

/// `uv_get_total_memory`.
pub(crate) fn total_memory() -> f64 {
    match meminfo("MemTotal:") {
        0 => sysinfo().map_or(0.0, |info| info.totalram as f64 * info.mem_unit as f64),
        bytes => bytes as f64,
    }
}

/// `uv_get_free_memory`.
pub(crate) fn free_memory() -> f64 {
    match meminfo("MemAvailable:") {
        0 => sysinfo().map_or(0.0, |info| info.freeram as f64 * info.mem_unit as f64),
        bytes => bytes as f64,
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
pub(crate) fn cpu_info() -> Result<Vec<(String, [f64; 6])>, i32> {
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

/// The hardware address of a link-layer entry of getifaddrs' list (an
/// AF_PACKET `sockaddr_ll`); None for an address entry. `ifa_addr` is
/// not null.
pub(crate) fn link_address(ent: &libc::ifaddrs) -> Option<[u8; 6]> {
    // SAFETY: the caller checked `ifa_addr`; an AF_PACKET address is a sockaddr_ll.
    unsafe {
        if (*ent.ifa_addr).sa_family as libc::c_int != libc::AF_PACKET {
            return None;
        }
        let sll = &*(ent.ifa_addr as *const libc::sockaddr_ll);
        let mut mac = [0; 6];
        mac.copy_from_slice(&sll.sll_addr[..6]);
        Some(mac)
    }
}

/// Whether interface `name` belongs to link `link`: alias interfaces
/// (`eth0:1`) share their link's physical address.
pub(crate) fn same_link(name: &[u8], link: &[u8]) -> bool {
    name.starts_with(link) && matches!(name.get(link.len()), None | Some(b':'))
}

/// `uv_resident_set_memory`: the second field of /proc/self/statm in pages.
/// A libuv error code (negative) when it cannot be read.
pub(crate) fn rss() -> f64 {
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

/// The process's file mode creation mask, read without changing it: the
/// `Umask:` line of /proc/self/status. `umask(2)` itself cannot read without
/// writing, and a write would race every thread of bruh.
pub(crate) fn umask() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(line.trim(), 8).ok()
}
