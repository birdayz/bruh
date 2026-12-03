//! Host-side resource and VMM observations for `HostService.Top`.
//!
//! Reads only cgroup v2 files and `/proc/<vmm>/stat` on the host; never opens
//! a socket or calls a guest, so a stalled or paused sandbox is reported in
//! microseconds without blocking.
use anyhow::Result;
use bruh_sandbox_api::pb;
use std::{fs, path::Path, time::Instant};

/// Process-local monotonic clock origin for `TopResponse.monotonic_ns`.
pub fn monotonic_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

/// Read one cgroup v2 directory's counters. Returns `None` when the cgroup
/// directory does not exist (e.g. a fake runtime in unit tests, or a torn-down
/// incarnation). Missing individual files inside an existing cgroup leave
/// their fields at zero so partial kernel controller support still reports the
/// rest.
pub fn read_cgroup(dir: &Path) -> Option<pb::CgroupSample> {
    if !dir.is_dir() {
        return None;
    }
    let mut sample = pb::CgroupSample::default();
    if let Ok(text) = fs::read_to_string(dir.join("cpu.stat")) {
        parse_cpu_stat(&text, &mut sample);
    }
    if let Ok(text) = fs::read_to_string(dir.join("memory.current")) {
        sample.memory_current_bytes = parse_single_u64(&text).unwrap_or(0);
    }
    if let Ok(text) = fs::read_to_string(dir.join("memory.peak")) {
        sample.memory_peak_bytes = parse_single_u64(&text).unwrap_or(0);
    }
    if let Ok(text) = fs::read_to_string(dir.join("memory.stat")) {
        parse_memory_stat(&text, &mut sample);
    }
    if let Ok(text) = fs::read_to_string(dir.join("memory.events")) {
        parse_memory_events(&text, &mut sample);
    }
    if let Ok(text) = fs::read_to_string(dir.join("cpu.pressure")) {
        sample.cpu_some_avg10_bp = parse_psi_avg10_bp(&text, "some").unwrap_or(0);
    }
    if let Ok(text) = fs::read_to_string(dir.join("memory.pressure")) {
        sample.memory_some_avg10_bp = parse_psi_avg10_bp(&text, "some").unwrap_or(0);
        sample.memory_full_avg10_bp = parse_psi_avg10_bp(&text, "full").unwrap_or(0);
    }
    if let Ok(text) = fs::read_to_string(dir.join("io.pressure")) {
        sample.io_some_avg10_bp = parse_psi_avg10_bp(&text, "some").unwrap_or(0);
        sample.io_full_avg10_bp = parse_psi_avg10_bp(&text, "full").unwrap_or(0);
    }
    if let Ok(text) = fs::read_to_string(dir.join("io.stat")) {
        parse_io_stat(&text, &mut sample);
    }
    if let Ok(text) = fs::read_to_string(dir.join("pids.current")) {
        sample.pids_current = parse_single_u64(&text).unwrap_or(0).min(u32::MAX as u64) as u32;
    }
    Some(sample)
}

/// Read `/proc/<pid>/stat` state character and resident bytes (4 KiB pages).
pub fn read_proc_stat(pid: u32) -> Option<(String, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_bytes = if page > 0 { page as u64 } else { 4096 };
    parse_proc_stat(&text, page_bytes)
}

pub fn parse_proc_stat(text: &str, page_bytes: u64) -> Option<(String, u64)> {
    let after_comm = text.rfind(')')?.checked_add(1)?;
    let mut fields = text.get(after_comm..)?.split_whitespace();
    let state = fields.next()?;
    // state is field 3; rss is field 24 (20 fields after state).
    let rss_pages: i64 = fields.nth(20)?.parse().ok()?;
    let rss_bytes = (rss_pages.max(0) as u64).saturating_mul(page_bytes);
    Some((state.to_owned(), rss_bytes))
}

fn parse_single_u64(text: &str) -> Result<u64> {
    Ok(text.trim().parse()?)
}

pub fn parse_cpu_stat(text: &str, sample: &mut pb::CgroupSample) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(value) = val.parse::<u64>() else {
            continue;
        };
        match key {
            "usage_usec" => sample.cpu_usage_usec = value,
            "user_usec" => sample.cpu_user_usec = value,
            "system_usec" => sample.cpu_system_usec = value,
            "nr_periods" => sample.cpu_nr_periods = value,
            "nr_throttled" => sample.cpu_nr_throttled = value,
            "throttled_usec" => sample.cpu_throttled_usec = value,
            _ => {}
        }
    }
}

pub fn parse_memory_stat(text: &str, sample: &mut pb::CgroupSample) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(value) = val.parse::<u64>() else {
            continue;
        };
        match key {
            "anon" => sample.memory_anon_bytes = value,
            "file" => sample.memory_file_bytes = value,
            _ => {}
        }
    }
}

pub fn parse_memory_events(text: &str, sample: &mut pb::CgroupSample) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(value) = val.parse::<u64>() else {
            continue;
        };
        match key {
            "high" => sample.memory_high_events = value,
            "max" => sample.memory_max_events = value,
            "oom" => sample.memory_oom_events = value,
            "oom_kill" => sample.memory_oom_kill_events = value,
            _ => {}
        }
    }
}

/// Parse `some avg10=12.34 ...` into basis points (`1234`).
pub fn parse_psi_avg10_bp(text: &str, kind: &str) -> Option<u32> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some(kind) {
            continue;
        }
        for token in parts {
            if let Some(raw) = token.strip_prefix("avg10=") {
                let (whole, frac) = raw.split_once('.').unwrap_or((raw, "0"));
                let whole: u32 = whole.parse().ok()?;
                let mut frac_chars = frac.chars();
                let d1 = frac_chars.next().unwrap_or('0').to_digit(10)?;
                let d2 = frac_chars.next().unwrap_or('0').to_digit(10)?;
                return Some(whole.saturating_mul(100).saturating_add(d1 * 10 + d2));
            }
        }
    }
    None
}

pub fn parse_io_stat(text: &str, sample: &mut pb::CgroupSample) {
    let mut rbytes = 0u64;
    let mut wbytes = 0u64;
    for line in text.lines() {
        for token in line.split_whitespace().skip(1) {
            if let Some(v) = token.strip_prefix("rbytes=")
                && let Ok(n) = v.parse::<u64>()
            {
                rbytes = rbytes.saturating_add(n);
            } else if let Some(v) = token.strip_prefix("wbytes=")
                && let Ok(n) = v.parse::<u64>()
            {
                wbytes = wbytes.saturating_add(n);
            }
        }
    }
    sample.io_read_bytes = rbytes;
    sample.io_write_bytes = wbytes;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_v2_files_and_proc_stat() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("cpu.stat"),
            "usage_usec 900\nuser_usec 600\nsystem_usec 300\nnr_periods 50\nnr_throttled 5\nthrottled_usec 250\n",
        )
        .unwrap();
        fs::write(p.join("memory.current"), "1048576\n").unwrap();
        fs::write(p.join("memory.peak"), "2097152\n").unwrap();
        fs::write(p.join("memory.stat"), "anon 409600\nfile 614400\n").unwrap();
        fs::write(
            p.join("memory.events"),
            "low 0\nhigh 12\nmax 3\noom 1\noom_kill 0\n",
        )
        .unwrap();
        fs::write(
            p.join("cpu.pressure"),
            "some avg10=4.25 avg60=1.00 avg300=0.00 total=10\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .unwrap();
        fs::write(
            p.join("memory.pressure"),
            "some avg10=20.85 avg60=10.00 avg300=5.00 total=99\nfull avg10=18.05 avg60=9.00 avg300=4.00 total=88\n",
        )
        .unwrap();
        fs::write(
            p.join("io.pressure"),
            "some avg10=3.30 avg60=2.00 avg300=1.00 total=50\nfull avg10=2.15 avg60=1.00 avg300=0.50 total=40\n",
        )
        .unwrap();
        fs::write(
            p.join("io.stat"),
            "259:0 rbytes=1000 wbytes=2000 rios=1 wios=2\n254:0 rbytes=500 wbytes=700\n",
        )
        .unwrap();
        fs::write(p.join("pids.current"), "42\n").unwrap();

        let s = read_cgroup(p).unwrap();
        assert_eq!(s.cpu_usage_usec, 900);
        assert_eq!(s.cpu_user_usec, 600);
        assert_eq!(s.cpu_system_usec, 300);
        assert_eq!(s.cpu_nr_periods, 50);
        assert_eq!(s.cpu_nr_throttled, 5);
        assert_eq!(s.cpu_throttled_usec, 250);
        assert_eq!(s.memory_current_bytes, 1_048_576);
        assert_eq!(s.memory_peak_bytes, 2_097_152);
        assert_eq!(s.memory_anon_bytes, 409_600);
        assert_eq!(s.memory_file_bytes, 614_400);
        assert_eq!(s.memory_high_events, 12);
        assert_eq!(s.memory_max_events, 3);
        assert_eq!(s.memory_oom_events, 1);
        assert_eq!(s.memory_oom_kill_events, 0);
        assert_eq!(s.cpu_some_avg10_bp, 425);
        assert_eq!(s.memory_some_avg10_bp, 2085);
        assert_eq!(s.memory_full_avg10_bp, 1805);
        assert_eq!(s.io_some_avg10_bp, 330);
        assert_eq!(s.io_full_avg10_bp, 215);
        assert_eq!(s.io_read_bytes, 1500);
        assert_eq!(s.io_write_bytes, 2700);
        assert_eq!(s.pids_current, 42);

        let stat = "1210219 (firecracker) D 1 1210219 1210219 0 -1 4194560 100 0 5 0 10 20 0 0 20 0 11 0 12345 8613990400 2097152 18446744073709551615";
        let (state, rss) = parse_proc_stat(stat, 4096).unwrap();
        assert_eq!(state, "D");
        assert_eq!(rss, 2_097_152 * 4096);
    }
}
