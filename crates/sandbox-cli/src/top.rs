//! `bruh sandbox top [SB]`: live resource, cgroup, VMM and (for one sandbox)
//! guest process view.
//!
//! Host metrics come from `HostService.Top`, which reads only host cgroups and
//! `/proc` and never contacts a guest, so a stalled or paused VM is always
//! shown immediately. When a single Ready sandbox is named (or `--guest` is
//! used), the client also probes the guest under a short deadline and reports
//! `guest unresponsive` if it times out.

use crate::args::Top;
use crate::text::bytes;
use crate::{Io, Target};
use anyhow::{Result, bail};
use bruh_sandbox_api::client::Transport;
use bruh_sandbox_api::pb;
use bruh_sandbox_api::service::GuestServiceClient;
use buffa::Enumeration;
use pb::__buffa::oneof::process_event::Event;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

const SAMPLE_WINDOW: Duration = Duration::from_millis(250);
const GUEST_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default, Serialize)]
pub struct TopReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<pb::TopResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_rates: Option<CgroupRates>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sandbox_rates: BTreeMap<String, CgroupRates>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest: Option<GuestSnapshot>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct CgroupRates {
    pub window_ms: u64,
    pub cpu_millis: u64,
    pub cpu_throttled_bp: u32,
    pub io_read_bytes_per_sec: u64,
    pub io_write_bytes_per_sec: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GuestSnapshot {
    pub responsive: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub loadavg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<GuestCpu>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<GuestMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk: Option<GuestDisk>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<GuestProcess>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct GuestCpu {
    pub user_pct: u32,
    pub system_pct: u32,
    pub idle_pct: u32,
    pub iowait_pct: u32,
    pub steal_pct: u32,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct GuestMemory {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub cached_bytes: u64,
    pub available_bytes: u64,
    pub major_faults: u64,
    pub major_faults_per_sec: u64,
    pub refaults_per_sec: u64,
    pub balloon_inflate_pages: u64,
    pub balloon_deflate_pages: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GuestDisk {
    pub device: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub read_bytes_per_sec: u64,
    pub write_bytes_per_sec: u64,
    pub inflight: u64,
    pub busy_pct: u32,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GuestProcess {
    pub pid: u32,
    pub state: String,
    pub cpu_pct: String,
    pub rss_bytes: u64,
    pub elapsed: String,
    pub command: String,
}

pub async fn run(args: Top, target: &Target, json: bool, io: &mut Io) -> Result<i32> {
    if args.interval.is_zero() {
        bail!("--interval must be positive");
    }
    let once = args.once || json || !io.terminal;
    if once {
        let report = collect_once(&args, target).await?;
        write_report(io, json, false, &report).await?;
        return Ok(0);
    }

    let mut prev_host: Option<pb::TopResponse> = None;
    let mut prev_guest: Option<RawGuestSample> = None;
    let mut sigint = if io.signals {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok()
    } else {
        None
    };
    let mut sigterm = if io.signals {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok()
    } else {
        None
    };

    loop {
        let started = Instant::now();
        let (report, next_host, next_guest) =
            collect_step(&args, target, prev_host.as_ref(), prev_guest.as_ref()).await?;
        prev_host = next_host;
        prev_guest = next_guest;
        write_report(io, false, true, &report).await?;

        let wait = args.interval.saturating_sub(started.elapsed());
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = async {
                match &mut sigint {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending().await,
                }
            } => break,
            _ = async {
                match &mut sigterm {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending().await,
                }
            } => break,
        }
    }
    Ok(0)
}

async fn write_report(io: &mut Io, json: bool, clear: bool, report: &TopReport) -> Result<()> {
    let mut out = String::new();
    if clear {
        out.push_str("\x1b[2J\x1b[H");
    }
    if json {
        out.push_str(&serde_json::to_string_pretty(report)?);
        out.push('\n');
    } else {
        out.push_str(&render(report));
    }
    io.stdout.write_all(out.as_bytes()).await?;
    io.stdout.flush().await?;
    Ok(())
}

async fn collect_once(args: &Top, target: &Target) -> Result<TopReport> {
    if target.is_guest() {
        if args.sandbox.is_some() {
            bail!("--guest talks to one guest; do not name a sandbox");
        }
        let client = target.guest(None)?;
        let guest = probe_guest_window(&client).await;
        return Ok(TopReport {
            guest: Some(guest),
            ..Default::default()
        });
    }
    let host = target.host("top")?;
    let sandbox = args.sandbox.clone().unwrap_or_default();
    let first = host
        .hosts()
        .top(pb::TopRequest {
            sandbox: sandbox.clone(),
            ..Default::default()
        })
        .await?
        .into_owned();
    let guest_client = single_running_guest(target, &args.sandbox, &first);
    let (second, guest) = match guest_client {
        Some(client) => {
            let host_second = async {
                tokio::time::sleep(SAMPLE_WINDOW).await;
                host.hosts()
                    .top(pb::TopRequest {
                        sandbox,
                        ..Default::default()
                    })
                    .await
            };
            let (second, guest) = tokio::join!(host_second, probe_guest_window(&client));
            (second?.into_owned(), Some(guest))
        }
        None => {
            if has_any_cgroup(&first) {
                tokio::time::sleep(SAMPLE_WINDOW).await;
                let second = host
                    .hosts()
                    .top(pb::TopRequest {
                        sandbox,
                        ..Default::default()
                    })
                    .await?
                    .into_owned();
                (second, None)
            } else {
                (first.clone(), None)
            }
        }
    };
    Ok(build_report(Some(&first), second, guest))
}

async fn collect_step(
    args: &Top,
    target: &Target,
    prev_host: Option<&pb::TopResponse>,
    prev_guest: Option<&RawGuestSample>,
) -> Result<(TopReport, Option<pb::TopResponse>, Option<RawGuestSample>)> {
    if target.is_guest() {
        if args.sandbox.is_some() {
            bail!("--guest talks to one guest; do not name a sandbox");
        }
        let client = target.guest(None)?;
        let (guest, next_raw) = probe_guest_step(&client, prev_guest).await;
        return Ok((
            TopReport {
                guest: Some(guest),
                ..Default::default()
            },
            None,
            next_raw,
        ));
    }
    let host = target.host("top")?;
    let sandbox = args.sandbox.clone().unwrap_or_default();
    let current = host
        .hosts()
        .top(pb::TopRequest {
            sandbox,
            ..Default::default()
        })
        .await?
        .into_owned();
    let (guest, next_guest) = match single_running_guest(target, &args.sandbox, &current) {
        Some(client) => {
            let (g, raw) = probe_guest_step(&client, prev_guest).await;
            (Some(g), raw)
        }
        None => (None, None),
    };
    let report = build_report(prev_host, current.clone(), guest);
    Ok((report, Some(current), next_guest))
}

fn single_running_guest(
    target: &Target,
    requested: &Option<String>,
    top: &pb::TopResponse,
) -> Option<GuestServiceClient<Transport>> {
    requested.as_ref()?;
    let entry = top.sandboxes.first()?;
    let sandbox = entry.sandbox.as_option()?;
    if bruh_sandbox_api::lifecycle::readiness(sandbox) != pb::ConditionStatus::CONDITION_STATUS_TRUE
    {
        return None;
    }
    target.guest(Some(&sandbox.id)).ok()
}

fn has_any_cgroup(top: &pb::TopResponse) -> bool {
    top.pool.as_option().is_some_and(|p| p.cgroup.is_set())
        || top.sandboxes.iter().any(|s| s.cgroup.is_set())
}

fn build_report(
    prev: Option<&pb::TopResponse>,
    current: pb::TopResponse,
    guest: Option<GuestSnapshot>,
) -> TopReport {
    let dt_ns = prev
        .map(|p| current.monotonic_ns.saturating_sub(p.monotonic_ns))
        .unwrap_or(0);
    let pool_rates = current.pool.as_option().and_then(|pool| {
        let cur = pool.cgroup.as_option()?;
        let prev_cg = prev
            .and_then(|p| p.pool.as_option())
            .and_then(|p| p.cgroup.as_option());
        cgroup_rates(prev_cg, cur, dt_ns)
    });
    let mut sandbox_rates = BTreeMap::new();
    for entry in &current.sandboxes {
        let Some(sb) = entry.sandbox.as_option() else {
            continue;
        };
        let Some(cur) = entry.cgroup.as_option() else {
            continue;
        };
        let prev_cg = prev.and_then(|p| {
            p.sandboxes
                .iter()
                .find(|s| s.sandbox.as_option().is_some_and(|x| x.id == sb.id))
                .and_then(|s| s.cgroup.as_option())
        });
        if let Some(rates) = cgroup_rates(prev_cg, cur, dt_ns) {
            sandbox_rates.insert(sb.id.clone(), rates);
        }
    }
    TopReport {
        host: Some(current),
        pool_rates,
        sandbox_rates,
        guest,
    }
}

pub fn cgroup_rates(
    prev: Option<&pb::CgroupSample>,
    cur: &pb::CgroupSample,
    dt_ns: u64,
) -> Option<CgroupRates> {
    let prev = prev?;
    if dt_ns == 0 {
        return None;
    }
    let window_usec = (dt_ns / 1000).max(1);
    let du = cur.cpu_usage_usec.saturating_sub(prev.cpu_usage_usec);
    let cpu_millis = du.saturating_mul(1000) / window_usec;
    let dp = cur.cpu_nr_periods.saturating_sub(prev.cpu_nr_periods);
    let dth = cur.cpu_nr_throttled.saturating_sub(prev.cpu_nr_throttled);
    let cpu_throttled_bp = dth
        .saturating_mul(10_000)
        .checked_div(dp)
        .unwrap_or(0)
        .min(10_000) as u32;
    let dr = cur.io_read_bytes.saturating_sub(prev.io_read_bytes);
    let dw = cur.io_write_bytes.saturating_sub(prev.io_write_bytes);
    let io_read_bytes_per_sec = (dr as u128 * 1_000_000_000 / dt_ns as u128) as u64;
    let io_write_bytes_per_sec = (dw as u128 * 1_000_000_000 / dt_ns as u128) as u64;
    Some(CgroupRates {
        window_ms: (dt_ns / 1_000_000).max(1),
        cpu_millis,
        cpu_throttled_bp,
        io_read_bytes_per_sec,
        io_write_bytes_per_sec,
    })
}

// ---------------------------------------------------------------- guest probe

#[derive(Clone, Debug)]
struct RawGuestSample {
    at: Instant,
    cpu_counters: Option<[u64; 8]>,
    major_faults: u64,
    refaults: u64,
    disk_sectors: Option<(String, u64, u64, u64, u64)>, // dev, r_sec, w_sec, inflight, io_ms
}

const GUEST_SCRIPT: &str = r#"
printf '==LOADAVG==\n'; cat /proc/loadavg 2>/dev/null || true
printf '==UPTIME==\n'; cat /proc/uptime 2>/dev/null || true
printf '==STAT==\n'; head -n 1 /proc/stat 2>/dev/null || true
printf '==MEMINFO==\n'; grep -E '^(MemTotal|MemFree|MemAvailable|Buffers|Cached|Shmem):' /proc/meminfo 2>/dev/null || true
printf '==VMSTAT==\n'; grep -E '^(pgmajfault|workingset_refault_file|workingset_refault|balloon_inflate|balloon_deflate) ' /proc/vmstat 2>/dev/null || true
printf '==DF==\n'; df -B1 / 2>/dev/null | tail -n 1 || true
printf '==DISKSTAT==\n'
for b in /sys/block/vd* /sys/block/sd*; do
  [ -r "$b/stat" ] && printf '%s %s\n' "${b##*/}" "$(cat "$b/stat")"
done
printf '==PS==\n'; ps -eo pid=,stat=,pcpu=,rss=,etime=,args= --sort=-pcpu 2>/dev/null | head -n 12 || true
"#;

async fn probe_guest_window(client: &GuestServiceClient<Transport>) -> GuestSnapshot {
    let (first, raw1) = probe_guest_step(client, None).await;
    if !first.responsive || raw1.is_none() {
        return first;
    }
    tokio::time::sleep(SAMPLE_WINDOW).await;
    let (second, _) = probe_guest_step(client, raw1.as_ref()).await;
    if second.responsive { second } else { first }
}

async fn probe_guest_step(
    client: &GuestServiceClient<Transport>,
    prev: Option<&RawGuestSample>,
) -> (GuestSnapshot, Option<RawGuestSample>) {
    match tokio::time::timeout(GUEST_PROBE_TIMEOUT, run_guest_script(client)).await {
        Ok(Ok(text)) => parse_guest_output(&text, Instant::now(), prev),
        Ok(Err(error)) => (
            GuestSnapshot {
                responsive: false,
                error: error.to_string(),
                ..Default::default()
            },
            None,
        ),
        Err(_) => (
            GuestSnapshot {
                responsive: false,
                error: format!(
                    "guest unresponsive (timed out after {}s)",
                    GUEST_PROBE_TIMEOUT.as_secs()
                ),
                ..Default::default()
            },
            None,
        ),
    }
}

async fn run_guest_script(client: &GuestServiceClient<Transport>) -> Result<String> {
    let mut stream = client
        .run(pb::RunRequest {
            process: pb::ProcessSpec {
                shell: GUEST_SCRIPT.into(),
                working_directory: "/".into(),
                timeout_ms: GUEST_PROBE_TIMEOUT.as_millis() as u64,
                output_limit_bytes: 256 * 1024,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await?;
    let mut out = Vec::new();
    while let Some(message) = stream.message().await? {
        let response: pb::RunResponse = message.to_owned_message();
        if let Some(Event::Stdout(data)) = response.event.into_option().and_then(|e| e.event) {
            out.extend_from_slice(&data);
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn parse_guest_output(
    text: &str,
    now: Instant,
    prev: Option<&RawGuestSample>,
) -> (GuestSnapshot, Option<RawGuestSample>) {
    let mut sections: BTreeMap<&str, String> = BTreeMap::new();
    let mut current = "";
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("==").and_then(|s| s.strip_suffix("==")) {
            current = name;
            sections.entry(current).or_default();
        } else if !current.is_empty() {
            let entry = sections.entry(current).or_default();
            if !entry.is_empty() {
                entry.push('\n');
            }
            entry.push_str(line);
        }
    }

    let loadavg = sections
        .get("LOADAVG")
        .and_then(|s| {
            let mut p = s.split_whitespace();
            Some(format!("{} {} {}", p.next()?, p.next()?, p.next()?))
        })
        .unwrap_or_default();
    let uptime_secs = sections
        .get("UPTIME")
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u64>().ok());

    let cpu_counters = sections
        .get("STAT")
        .and_then(|s| parse_proc_stat_cpu(s.lines().next().unwrap_or_default()));
    let dt = prev
        .map(|p| now.saturating_duration_since(p.at))
        .unwrap_or_default();
    let dt_ms = dt.as_millis() as u64;
    let cpu = match (prev.and_then(|p| p.cpu_counters), cpu_counters) {
        (Some(a), Some(b)) if dt_ms > 0 => compute_guest_cpu(a, b),
        _ => None,
    };

    let (mut memory, major_faults, refaults) = parse_guest_memory(
        sections.get("MEMINFO").map(String::as_str).unwrap_or(""),
        sections.get("VMSTAT").map(String::as_str).unwrap_or(""),
    );
    if let (Some(mem), Some(p)) = (&mut memory, prev)
        && dt_ms > 0
    {
        mem.major_faults_per_sec = major_faults
            .saturating_sub(p.major_faults)
            .saturating_mul(1000)
            / dt_ms;
        mem.refaults_per_sec = refaults.saturating_sub(p.refaults).saturating_mul(1000) / dt_ms;
    }

    let (disk, disk_sectors) = parse_guest_disk(
        sections.get("DF").map(String::as_str).unwrap_or(""),
        sections.get("DISKSTAT").map(String::as_str).unwrap_or(""),
        prev.and_then(|p| p.disk_sectors.as_ref()),
        dt_ms,
    );

    let processes = parse_guest_ps(sections.get("PS").map(String::as_str).unwrap_or(""));

    let raw = RawGuestSample {
        at: now,
        cpu_counters,
        major_faults,
        refaults,
        disk_sectors,
    };
    (
        GuestSnapshot {
            responsive: true,
            error: String::new(),
            loadavg,
            uptime_secs,
            cpu,
            memory,
            disk,
            processes,
        },
        Some(raw),
    )
}

fn parse_proc_stat_cpu(line: &str) -> Option<[u64; 8]> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let mut out = [0u64; 8];
    for slot in &mut out {
        *slot = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    }
    Some(out)
}

fn compute_guest_cpu(a: [u64; 8], b: [u64; 8]) -> Option<GuestCpu> {
    let d: Vec<u64> = a
        .iter()
        .zip(b.iter())
        .map(|(x, y)| y.saturating_sub(*x))
        .collect();
    let total: u64 = d.iter().sum();
    if total == 0 {
        return None;
    }
    let pct = |v: u64| ((v.saturating_mul(100) + total / 2) / total).min(100) as u32;
    Some(GuestCpu {
        user_pct: pct(d[0] + d[1]),
        system_pct: pct(d[2] + d[5] + d[6]),
        idle_pct: pct(d[3]),
        iowait_pct: pct(d[4]),
        steal_pct: pct(d[7]),
    })
}

fn parse_guest_memory(meminfo: &str, vmstat: &str) -> (Option<GuestMemory>, u64, u64) {
    let mut map: BTreeMap<&str, u64> = BTreeMap::new();
    for line in meminfo.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next().and_then(|k| k.strip_suffix(':')) else {
            continue;
        };
        if let Some(kib) = parts.next().and_then(|v| v.parse::<u64>().ok()) {
            map.insert(key, kib.saturating_mul(1024));
        }
    }
    let mut vm: BTreeMap<&str, u64> = BTreeMap::new();
    for line in vmstat.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(k), Some(v)) = (parts.next(), parts.next().and_then(|v| v.parse().ok())) {
            vm.insert(k, v);
        }
    }
    let major = vm.get("pgmajfault").copied().unwrap_or(0);
    let refaults = vm
        .get("workingset_refault_file")
        .or_else(|| vm.get("workingset_refault"))
        .copied()
        .unwrap_or(0);
    let Some(&total) = map.get("MemTotal") else {
        return (None, major, refaults);
    };
    let free = map.get("MemFree").copied().unwrap_or(0);
    let available = map.get("MemAvailable").copied().unwrap_or(free);
    let cached = map
        .get("Buffers")
        .copied()
        .unwrap_or(0)
        .saturating_add(map.get("Cached").copied().unwrap_or(0));
    let used = total.saturating_sub(free).saturating_sub(cached);
    (
        Some(GuestMemory {
            total_bytes: total,
            used_bytes: used,
            cached_bytes: cached,
            available_bytes: available,
            major_faults: major,
            major_faults_per_sec: 0,
            refaults_per_sec: 0,
            balloon_inflate_pages: vm.get("balloon_inflate").copied().unwrap_or(0),
            balloon_deflate_pages: vm.get("balloon_deflate").copied().unwrap_or(0),
        }),
        major,
        refaults,
    )
}

#[allow(clippy::type_complexity)]
fn parse_guest_disk(
    df: &str,
    diskstat: &str,
    prev: Option<&(String, u64, u64, u64, u64)>,
    dt_ms: u64,
) -> (Option<GuestDisk>, Option<(String, u64, u64, u64, u64)>) {
    let mut df_parts = df.split_whitespace();
    let df_dev = df_parts.next().unwrap_or_default();
    let total_bytes = df_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let used_bytes = df_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let available_bytes = df_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);

    let preferred = df_dev.strip_prefix("/dev/").unwrap_or("");
    let mut chosen: Option<(String, Vec<u64>)> = None;
    for line in diskstat.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let nums: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
        if nums.len() >= 10 {
            if name == preferred || chosen.is_none() {
                chosen = Some((name.to_owned(), nums));
            }
            if name == preferred {
                break;
            }
        }
    }

    let raw = chosen
        .as_ref()
        .map(|(name, n)| (name.clone(), n[2], n[6], n[8], n[9]));
    if total_bytes == 0 && raw.is_none() {
        return (None, None);
    }
    let (device, r_sec, w_sec, inflight, io_ms) = raw.clone().unwrap_or_else(|| {
        (
            if preferred.is_empty() {
                "root".into()
            } else {
                preferred.into()
            },
            0,
            0,
            0,
            0,
        )
    });
    let (mut read_bps, mut write_bps, mut busy_pct) = (0, 0, 0);
    if let Some((prev_dev, pr, pw, _, pio)) = prev
        && prev_dev == &device
        && dt_ms > 0
    {
        read_bps = r_sec.saturating_sub(*pr).saturating_mul(512_000) / dt_ms;
        write_bps = w_sec.saturating_sub(*pw).saturating_mul(512_000) / dt_ms;
        busy_pct = (io_ms.saturating_sub(*pio).saturating_mul(100) / dt_ms).min(100) as u32;
    }
    (
        Some(GuestDisk {
            device,
            total_bytes,
            used_bytes,
            available_bytes,
            read_bytes_per_sec: read_bps,
            write_bytes_per_sec: write_bps,
            inflight,
            busy_pct,
        }),
        raw,
    )
}

fn parse_guest_ps(ps: &str) -> Vec<GuestProcess> {
    let mut out = Vec::new();
    for line in ps.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(state) = parts.next() else { continue };
        let Some(cpu_pct) = parts.next() else {
            continue;
        };
        let Some(rss_kib) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(elapsed) = parts.next() else {
            continue;
        };
        let command: String = parts.collect::<Vec<_>>().join(" ");
        if command.contains("==LOADAVG==") || command.starts_with("ps -eo pid=") {
            continue;
        }
        out.push(GuestProcess {
            pid,
            state: state.into(),
            cpu_pct: cpu_pct.into(),
            rss_bytes: rss_kib.saturating_mul(1024),
            elapsed: elapsed.into(),
            command: truncate(&command, 72),
        });
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------- rendering

pub fn render(report: &TopReport) -> String {
    let mut out = String::new();
    if let Some(host) = &report.host {
        out.push_str(&render_host_header(host, report.pool_rates.as_ref()));
        if host.sandboxes.len() == 1 && report.guest.is_some() {
            out.push('\n');
            out.push_str(&render_single_sandbox(
                &host.sandboxes[0],
                host.sandboxes[0]
                    .sandbox
                    .as_option()
                    .and_then(|s| report.sandbox_rates.get(&s.id)),
            ));
        } else {
            out.push('\n');
            out.push_str(&render_sandbox_table(
                &host.sandboxes,
                &report.sandbox_rates,
            ));
        }
    }
    if let Some(guest) = &report.guest {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&render_guest(guest));
    }
    out
}

fn bp(v: u32) -> String {
    format!("{}.{:02}%", v / 100, v % 100)
}

fn cores(millis: u64) -> String {
    format!("{:.2}c", millis as f64 / 1000.0)
}

fn short_state(state: &buffa::EnumValue<pb::SandboxState>) -> String {
    match state.as_known() {
        Some(known) => known
            .proto_name()
            .strip_prefix("SANDBOX_STATE_")
            .unwrap_or(known.proto_name())
            .to_ascii_lowercase(),
        None => state.to_i32().to_string(),
    }
}

fn short_runtime(runtime: &buffa::EnumValue<pb::Runtime>) -> String {
    match runtime.as_known() {
        Some(pb::Runtime::RUNTIME_FIRECRACKER) => "firecracker".into(),
        Some(pb::Runtime::RUNTIME_GVISOR) => "gvisor".into(),
        _ => "-".into(),
    }
}

fn render_host_header(host: &pb::TopResponse, pool_rates: Option<&CgroupRates>) -> String {
    let mut lines = Vec::new();
    if let Some(pool) = host.pool.as_option() {
        lines.push(format!(
            "host   mem avail {} (floor {}), disk free {}",
            bytes(host.host_available_memory_bytes),
            bytes(pool.minimum_available_bytes),
            bytes(host.host_free_disk_bytes),
        ));
        if let Some(cg) = pool.cgroup.as_option() {
            let cpu_part = match pool_rates {
                Some(r) => format!(
                    "cpu {}/{} (thr {})",
                    cores(r.cpu_millis),
                    cores(pool.cpu_millis.into()),
                    bp(r.cpu_throttled_bp)
                ),
                None => format!("cpu cap {}", cores(pool.cpu_millis.into())),
            };
            lines.push(format!(
                "pool   {}, mem {} / high {} / max {} (events high={} oom={}), psi mem {}/{} io {}",
                cpu_part,
                bytes(cg.memory_current_bytes),
                bytes(pool.memory_high_bytes),
                bytes(pool.memory_bytes),
                cg.memory_high_events,
                cg.memory_oom_events + cg.memory_oom_kill_events,
                bp(cg.memory_some_avg10_bp),
                bp(cg.memory_full_avg10_bp),
                bp(cg.io_some_avg10_bp),
            ));
        } else {
            lines.push(format!(
                "pool   cpu cap {}, mem high {} / max {}, requests {}/{}, limits {}/{}",
                cores(pool.cpu_millis.into()),
                bytes(pool.memory_high_bytes),
                bytes(pool.memory_bytes),
                cores(pool.cpu_request_millis),
                bytes(pool.memory_request_bytes),
                cores(pool.cpu_limit_millis),
                bytes(pool.memory_limit_bytes),
            ));
        }
    } else {
        lines.push(format!(
            "host   mem avail {}, disk free {}",
            bytes(host.host_available_memory_bytes),
            bytes(host.host_free_disk_bytes),
        ));
    }
    lines.join("\n") + "\n"
}

fn render_sandbox_table(
    sandboxes: &[pb::SandboxTop],
    rates: &BTreeMap<String, CgroupRates>,
) -> String {
    if sandboxes.is_empty() {
        return "no sandboxes\n".into();
    }
    let header = [
        "SANDBOX",
        "STATE",
        "READY",
        "DESIRED",
        "RT",
        "CPU",
        "THR",
        "MEM (CUR/REQ/LIM)",
        "HIGH/OOM",
        "PSI(M/IO)",
        "VMM/BALLOON",
        "IO(R/W)",
        "CALLS",
    ];
    let mut rows = Vec::with_capacity(sandboxes.len());
    for entry in sandboxes {
        let Some(sb) = entry.sandbox.as_option() else {
            continue;
        };
        let label = if sb.name.is_empty() {
            sb.id.chars().take(8).collect()
        } else {
            format!(
                "{} ({})",
                sb.name,
                sb.id.chars().take(8).collect::<String>()
            )
        };
        let res = sb
            .effective_resources
            .as_option()
            .unwrap_or(&sb.spec.resources);
        let rate = rates.get(&sb.id);
        let cg = entry.cgroup.as_option();
        let cpu_col = match rate {
            Some(r) => format!("{}/{}", cores(r.cpu_millis), cores(res.cpu_millis.into())),
            None => format!("-/{}", cores(res.cpu_millis.into())),
        };
        let thr_col = match rate {
            Some(r) => bp(r.cpu_throttled_bp),
            None => "-".into(),
        };
        let mem_col = match cg {
            Some(c) => format!(
                "{}/{}/{}",
                bytes(c.memory_current_bytes),
                bytes(res.memory_request_bytes),
                bytes(res.memory_bytes)
            ),
            None => format!(
                "-/{}/{}",
                bytes(res.memory_request_bytes),
                bytes(res.memory_bytes)
            ),
        };
        let events_col = match cg {
            Some(c) => format!(
                "{}/{}",
                c.memory_high_events,
                c.memory_oom_events + c.memory_oom_kill_events
            ),
            None => "-".into(),
        };
        let psi_col = match cg {
            Some(c) => format!("{}/{}", bp(c.memory_some_avg10_bp), bp(c.io_some_avg10_bp)),
            None => "-".into(),
        };
        let vmm_col = match entry.firecracker.as_option() {
            Some(fc) => {
                let st = if fc.vmm_state.is_empty() {
                    "?"
                } else {
                    &fc.vmm_state
                };
                if fc.balloon_managed {
                    format!(
                        "{st} bal {}/{}",
                        bytes(fc.balloon_actual_bytes),
                        bytes(fc.balloon_target_bytes)
                    )
                } else {
                    format!("{st} bal off")
                }
            }
            None => "-".into(),
        };
        let io_col = match rate {
            Some(r) => format!(
                "{}/s {}/s",
                bytes(r.io_read_bytes_per_sec),
                bytes(r.io_write_bytes_per_sec)
            ),
            None => "-".into(),
        };
        rows.push(vec![
            label,
            short_state(sb.status.as_option().map(|s| &s.phase).unwrap_or(&sb.state)),
            crate::text::readiness(sb),
            crate::text::desired(sb),
            short_runtime(&sb.runtime),
            cpu_col,
            thr_col,
            mem_col,
            events_col,
            psi_col,
            vmm_col,
            io_col,
            entry.active_calls.to_string(),
        ]);
    }
    aligned_table(&header, rows)
}

fn render_single_sandbox(entry: &pb::SandboxTop, rate: Option<&CgroupRates>) -> String {
    let Some(sb) = entry.sandbox.as_option() else {
        return String::new();
    };
    let res = sb
        .effective_resources
        .as_option()
        .unwrap_or(&sb.spec.resources);
    let mut lines = Vec::new();
    let title = if sb.name.is_empty() {
        sb.id.clone()
    } else {
        format!("{} ({})", sb.name, sb.id)
    };
    lines.push(format!(
        "sandbox  {title}  state={}  ready={}  desired={}  runtime={}  active_calls={}",
        short_state(sb.status.as_option().map(|s| &s.phase).unwrap_or(&sb.state)),
        crate::text::readiness(sb),
        crate::text::desired(sb),
        short_runtime(&sb.runtime),
        entry.active_calls,
    ));
    if let Some(cg) = entry.cgroup.as_option() {
        let cpu_str = match rate {
            Some(r) => format!(
                "{} / req {} / lim {} (throttled {})",
                cores(r.cpu_millis),
                cores(res.cpu_request_millis.into()),
                cores(res.cpu_millis.into()),
                bp(r.cpu_throttled_bp),
            ),
            None => format!(
                "req {} / lim {} (throttled_periods={}/{})",
                cores(res.cpu_request_millis.into()),
                cores(res.cpu_millis.into()),
                cg.cpu_nr_throttled,
                cg.cpu_nr_periods,
            ),
        };
        let io_str = match rate {
            Some(r) => format!(
                "read {}/s, write {}/s",
                bytes(r.io_read_bytes_per_sec),
                bytes(r.io_write_bytes_per_sec)
            ),
            None => format!(
                "read total {}, write total {}",
                bytes(cg.io_read_bytes),
                bytes(cg.io_write_bytes)
            ),
        };
        lines.push(format!(
            "cgroup   cpu {cpu_str}, pids {}/{}",
            cg.pids_current, res.pids_limit
        ));
        lines.push(format!(
            "         mem {} (anon {}, file {}, peak {}) / req {} / lim {}, events high={} max={} oom={}",
            bytes(cg.memory_current_bytes),
            bytes(cg.memory_anon_bytes),
            bytes(cg.memory_file_bytes),
            bytes(cg.memory_peak_bytes),
            bytes(res.memory_request_bytes),
            bytes(res.memory_bytes),
            cg.memory_high_events,
            cg.memory_max_events,
            cg.memory_oom_events + cg.memory_oom_kill_events,
        ));
        lines.push(format!(
            "         psi cpu {} mem {}/{} io {}/{}, io {io_str}",
            bp(cg.cpu_some_avg10_bp),
            bp(cg.memory_some_avg10_bp),
            bp(cg.memory_full_avg10_bp),
            bp(cg.io_some_avg10_bp),
            bp(cg.io_full_avg10_bp),
        ));
    }
    if let Some(fc) = entry.firecracker.as_option() {
        let st = if fc.vmm_state.is_empty() {
            "?"
        } else {
            &fc.vmm_state
        };
        let bal = if fc.balloon_managed {
            format!(
                "managed actual {} / target {}",
                bytes(fc.balloon_actual_bytes),
                bytes(fc.balloon_target_bytes)
            )
        } else {
            "unmanaged".into()
        };
        lines.push(format!(
            "vmm      state={st} rss={}  balloon {bal}",
            bytes(fc.vmm_rss_bytes),
        ));
    }
    if !sb.error.is_empty() {
        lines.push(format!("error    {}", sb.error));
    }
    lines.join("\n") + "\n"
}

fn render_guest(guest: &GuestSnapshot) -> String {
    if !guest.responsive {
        return format!("guest    UNRESPONSIVE: {}\n", guest.error);
    }
    let mut lines = Vec::new();
    let up = guest
        .uptime_secs
        .map(|s| format!("up {}m{:02}s", s / 60, s % 60))
        .unwrap_or_default();
    let cpu_str = guest
        .cpu
        .map(|c| {
            format!(
                "cpu user={}% sys={}% idle={}% iowait={}% steal={}%",
                c.user_pct, c.system_pct, c.idle_pct, c.iowait_pct, c.steal_pct
            )
        })
        .unwrap_or_default();
    lines.push(format!(
        "guest    load {}  {}  {}",
        guest.loadavg, up, cpu_str
    ));
    if let Some(m) = &guest.memory {
        lines.push(format!(
            "         mem used {} / cache {} / avail {} of {}, majflt {}/s (total {}), refault {}/s",
            bytes(m.used_bytes),
            bytes(m.cached_bytes),
            bytes(m.available_bytes),
            bytes(m.total_bytes),
            m.major_faults_per_sec,
            m.major_faults,
            m.refaults_per_sec,
        ));
    }
    if let Some(d) = &guest.disk {
        lines.push(format!(
            "         disk / ({}) used {} / avail {} of {}, read {}/s write {}/s inflight={} busy={}%",
            d.device,
            bytes(d.used_bytes),
            bytes(d.available_bytes),
            bytes(d.total_bytes),
            bytes(d.read_bytes_per_sec),
            bytes(d.write_bytes_per_sec),
            d.inflight,
            d.busy_pct,
        ));
    }
    if !guest.processes.is_empty() {
        let rows: Vec<Vec<String>> = guest
            .processes
            .iter()
            .map(|p| {
                vec![
                    p.pid.to_string(),
                    p.state.clone(),
                    p.cpu_pct.clone(),
                    bytes(p.rss_bytes),
                    p.elapsed.clone(),
                    p.command.clone(),
                ]
            })
            .collect();
        lines.push(String::new());
        let mut out = lines.join("\n") + "\n";
        out.push_str(&aligned_table(
            &["PID", "S", "%CPU", "RSS", "TIME", "COMMAND"],
            rows,
        ));
        return out;
    }
    lines.join("\n") + "\n"
}

fn aligned_table(header: &[&str], rows: Vec<Vec<String>>) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let header_row: Vec<String> = header.iter().map(|h| (*h).to_owned()).collect();
    for row in std::iter::once(header_row).chain(rows) {
        let mut line = String::new();
        for (index, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if index + 1 == widths.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}  "));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_guest_sections_and_rates() {
        let t0 = Instant::now();
        let sample1 = "\
==LOADAVG==
12.34 8.00 4.50 3/400 999
==UPTIME==
615.42 1000.00
==STAT==
cpu  1000 0 500 8000 300 0 0 200 0 0
==MEMINFO==
MemTotal:       16777216 kB
MemFree:         1048576 kB
MemAvailable:    9437184 kB
Buffers:          524288 kB
Cached:          8388608 kB
==VMSTAT==
pgmajfault 100
workingset_refault_file 2000
balloon_inflate 512
balloon_deflate 256
==DF==
/dev/vda 137438953472 34359738368 103079215104 26% /
==DISKSTAT==
vda 10 0 2048 100 20 0 4096 200 0 500 300
==PS==
 1234 R 119.5 1048576 01:23 compile --target x86_64
";
        let (snap1, raw1) = parse_guest_output(sample1, t0, None);
        assert!(snap1.responsive);
        assert_eq!(snap1.loadavg, "12.34 8.00 4.50");
        assert_eq!(snap1.uptime_secs, Some(615));
        assert_eq!(snap1.processes.len(), 1);
        assert_eq!(snap1.processes[0].pid, 1234);

        let sample2 = "\
==LOADAVG==
14.00 8.50 4.60 4/410 1001
==UPTIME==
616.42 1001.00
==STAT==
cpu  1600 0 600 8100 400 0 0 300 0 0
==MEMINFO==
MemTotal:       16777216 kB
MemFree:         1048576 kB
MemAvailable:    9437184 kB
Buffers:          524288 kB
Cached:          8388608 kB
==VMSTAT==
pgmajfault 150
workingset_refault_file 2500
balloon_inflate 512
balloon_deflate 256
==DF==
/dev/vda 137438953472 34359738368 103079215104 26% /
==DISKSTAT==
vda 20 0 4096 150 30 0 8192 250 7 1000 400
==PS==
 1234 R 119.5 1048576 01:24 compile --target x86_64
";
        let (snap2, _) = parse_guest_output(sample2, t0 + Duration::from_secs(1), raw1.as_ref());
        let cpu = snap2.cpu.unwrap();
        assert_eq!(cpu.user_pct, 60);
        assert_eq!(cpu.system_pct, 10);
        assert_eq!(cpu.iowait_pct, 10);
        assert_eq!(cpu.steal_pct, 10);
        let mem = snap2.memory.unwrap();
        assert_eq!(mem.major_faults_per_sec, 50);
        assert_eq!(mem.refaults_per_sec, 500);
        let disk = snap2.disk.unwrap();
        assert_eq!(disk.read_bytes_per_sec, 1_048_576);
        assert_eq!(disk.write_bytes_per_sec, 2_097_152);
        assert_eq!(disk.inflight, 7);
        assert_eq!(disk.busy_pct, 50);
    }
}
