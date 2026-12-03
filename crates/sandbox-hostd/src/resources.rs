//! Bounded, opt-in request admission. Pure accounting is separate from procfs
//! pressure and cgroup writes so offline tests never depend on host capacity.
use crate::backend::RuntimeKind;
use crate::error::{Code, fault, require};
use crate::records::{Resources, SandboxRecord};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn minimum_available_bytes() -> u64 {
    1 << 30
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePool {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    #[serde(default = "minimum_available_bytes")]
    pub minimum_available_bytes: u64,
    /// Admit memory limits whose sum exceeds `memory.high`. Off by default:
    /// guests fill their RAM with page cache, and with swap disabled a pool
    /// past `memory.high` throttles every incarnation until the guests stall.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub memory_overbooking: bool,
}

impl ResourcePool {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.cpu_millis > 0,
            "resource_pool.cpu_millis must be positive"
        );
        ensure!(
            self.minimum_available_bytes > 0,
            "resource_pool.minimum_available_bytes must be positive"
        );
        ensure!(
            (128 * 1024 * 1024..=i64::MAX as u64).contains(&self.memory_bytes)
                && self.memory_bytes.is_multiple_of(4096),
            "resource_pool.memory_bytes must be at least 128 MiB, page-aligned and fit signed limits"
        );
        Ok(())
    }

    /// The pool's throttle point: 90% of its memory budget, page-aligned.
    pub fn memory_high(&self) -> u64 {
        (self.memory_bytes / 10 * 9) & !4095
    }

    pub fn controls(&self) -> [(&'static str, String); 5] {
        [
            (
                "cpu.max",
                format!("{} 100000", u64::from(self.cpu_millis) * 100),
            ),
            ("memory.max", self.memory_bytes.to_string()),
            ("memory.high", self.memory_high().to_string()),
            ("memory.swap.max", "0".into()),
            ("memory.oom.group", "0".into()),
        ]
    }

    /// Host remains outside: the delegated parent must contain no processes.
    pub fn prepare(&self, parent: &Path) -> Result<PathBuf> {
        self.validate()?;
        crate::runtime::validate_cgroup_parent(parent)?;
        let total = parse_mem_field(&fs::read_to_string("/proc/meminfo")?, "MemTotal:")?;
        let mut ancestor_limits = Vec::new();
        for ancestor in parent
            .ancestors()
            .take_while(|path| path.starts_with("/sys/fs/cgroup"))
        {
            let path = ancestor.join("memory.max");
            match fs::read_to_string(&path) {
                Ok(value) => {
                    if let Some(limit) = parse_memory_max(&value)? {
                        ancestor_limits.push(limit);
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && ancestor == Path::new("/sys/fs/cgroup") => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("read ancestor memory budget {}", path.display())
                    });
                }
            }
        }
        self.validate_capacity(total, &ancestor_limits)?;
        ensure!(
            parent.file_name().is_none_or(|name| name != "pool"),
            "delegated parent must not itself be named pool"
        );
        let pool = parent.join("pool");
        let current = crate::runtime::parse_self_cgroup(&fs::read_to_string("/proc/self/cgroup")?)?;
        validate_manager_path(
            &Path::new("/sys/fs/cgroup").join(current.strip_prefix("/")?),
            &pool,
        )?;
        match fs::create_dir(&pool) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error).context("create resource pool cgroup"),
        }
        ensure!(
            fs::symlink_metadata(&pool)?.is_dir(),
            "resource pool is not a directory"
        );
        for (name, value) in self.controls() {
            crate::runtime::write_control(&pool.join(name), &value)?;
            ensure!(
                fs::read_to_string(pool.join(name))?.trim() == value,
                "resource pool control {name} was not enforced"
            );
        }
        crate::runtime::write_control(&pool.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
        crate::runtime::validate_cgroup_parent(&pool)?;
        Ok(pool)
    }

    /// Startup-only envelope check, with injectable physical/ancestor budgets.
    pub fn validate_capacity(&self, physical: u64, ancestors: &[u64]) -> Result<()> {
        let bound = ancestors.iter().copied().fold(physical, u64::min);
        let usable = bound
            .checked_sub(self.minimum_available_bytes)
            .context("resource pool memory safety floor exceeds host/ancestor capacity")?;
        ensure!(
            self.memory_bytes <= usable,
            "resource_pool.memory_bytes exceeds host/ancestor memory capacity after safety headroom"
        );
        Ok(())
    }

    pub fn admit(&self, usage: Usage, available: u64) -> Result<()> {
        require!(
            usage.cpu_request_millis <= u64::from(self.cpu_millis)
                && usage.memory_request_bytes <= self.memory_bytes,
            ResourceExhausted,
            "resource pool baseline requests exceed its CPU or memory budget"
        );
        require!(
            self.memory_overbooking || usage.memory_limit_bytes <= self.memory_high(),
            ResourceExhausted,
            "sandbox memory limits would total {} bytes, above the resource pool's throttle \
             point of {} bytes (90% of its budget); stop or shrink a sandbox first",
            usage.memory_limit_bytes,
            self.memory_high()
        );
        require!(
            available >= self.minimum_available_bytes,
            ResourceExhausted,
            "host MemAvailable {available} is below resource pool safety floor {}",
            self.minimum_available_bytes
        );
        Ok(())
    }
}

fn validate_manager_path(current: &Path, pool: &Path) -> Result<()> {
    ensure!(
        !current.starts_with(pool),
        "hostd must run outside resource pool cgroup; move it to the delegated parent's manager child"
    );
    Ok(())
}

/// Only these two exact parents are admissible during pool configuration changes.
pub fn cgroup_parents(active: &Path) -> [PathBuf; 2] {
    let root = if active.file_name().is_some_and(|name| name == "pool") {
        active.parent().expect("pool has parent")
    } else {
        active
    };
    [root.to_path_buf(), root.join("pool")]
}

/// OCI shares, proportional to the request, bounded to the kernel OCI range.
/// runsc's cgroup-v2 conversion is 1 + (shares - 2) * 9999 / 262142.
pub fn cpu_shares(request: u32) -> u64 {
    (u64::from(request) * 1024 / 1000).clamp(2, 262144)
}
pub fn cpu_weight(request: u32) -> u32 {
    (1 + (cpu_shares(request) - 2) * 9999 / 262142) as u32
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub cpu_request_millis: u64,
    pub memory_request_bytes: u64,
    pub cpu_limit_millis: u64,
    pub memory_limit_bytes: u64,
}

impl Usage {
    pub fn add(&mut self, resources: Resources, overhead: u64) -> Result<()> {
        let resources = resources.normalized();
        resources.validate()?;
        let add = |a: u64, b: u64| {
            a.checked_add(b)
                .ok_or_else(|| fault(Code::ResourceExhausted, "resource pool accounting overflow"))
        };
        self.cpu_request_millis =
            add(self.cpu_request_millis, resources.cpu_request_millis.into())?;
        self.memory_request_bytes = add(
            self.memory_request_bytes,
            add(resources.memory_request_bytes, overhead)?,
        )?;
        self.cpu_limit_millis = add(self.cpu_limit_millis, resources.cpu_millis.into())?;
        self.memory_limit_bytes = add(
            self.memory_limit_bytes,
            add(resources.memory_bytes, overhead)?,
        )?;
        Ok(())
    }
}

/// Keep uncertain ownership charged until teardown proves that it is gone.
pub fn claims_baseline(record: &SandboxRecord) -> bool {
    record.desired_execution == crate::records::DesiredExecution::Running
        || claims_state(
            &record.state,
            record.runtime.is_some() || record.planned_runtime.is_some(),
        )
}
fn claims_state(state: &str, owned: bool) -> bool {
    owned || matches!(state, "running" | "paused" | "creating")
}
pub fn overhead(kind: RuntimeKind, firecracker_overhead: u64) -> u64 {
    if kind == RuntimeKind::Firecracker {
        firecracker_overhead
    } else {
        0
    }
}

pub fn available_memory() -> Result<u64> {
    parse_mem_available(&fs::read_to_string("/proc/meminfo").context("read host memory pressure")?)
}
fn parse_memory_max(value: &str) -> Result<Option<u64>> {
    if value.trim() == "max" {
        Ok(None)
    } else {
        Ok(Some(value.trim().parse()?))
    }
}
fn parse_mem_available(value: &str) -> Result<u64> {
    parse_mem_field(value, "MemAvailable:")
}
fn parse_mem_field(value: &str, name: &str) -> Result<u64> {
    let mut matching = value.lines().filter_map(|line| line.strip_prefix(name));
    let line = matching.next().context("host MemAvailable unavailable")?;
    ensure!(matching.next().is_none(), "duplicate MemAvailable");
    let mut parts = line.split_whitespace();
    let kib = parts
        .next()
        .context("missing MemAvailable value")?
        .parse::<u64>()?;
    ensure!(
        parts.next() == Some("kB") && parts.next().is_none(),
        "invalid MemAvailable unit"
    );
    kib.checked_mul(1024).context("MemAvailable overflow")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;
    fn pool() -> ResourcePool {
        ResourcePool {
            cpu_millis: 2000,
            memory_bytes: 2 << 30,
            minimum_available_bytes: 1 << 30,
            memory_overbooking: false,
        }
    }
    fn overbooking_pool() -> ResourcePool {
        ResourcePool {
            memory_overbooking: true,
            ..pool()
        }
    }
    fn resources() -> Resources {
        Resources {
            cpu_millis: 2000,
            memory_bytes: 2 << 30,
            disk_bytes: 0,
            pids_limit: 128,
            cpu_request_millis: 500,
            memory_request_bytes: 256 << 20,
        }
    }
    #[test]
    fn memory_limits_must_fit_below_the_throttle_point_by_default() {
        let one = Resources {
            memory_bytes: 1 << 30,
            ..resources()
        };
        let mut usage = Usage::default();
        usage.add(one, 128 << 20).unwrap();
        pool().admit(usage, 1 << 30).unwrap();
        usage.add(one, 128 << 20).unwrap();
        // Requests (768 MiB) fit; limits (2.25 GiB) pass memory.high (1.8 GiB).
        let error = pool().admit(usage, 1 << 30).unwrap_err();
        assert_eq!(code_of(&error), Code::ResourceExhausted);
        assert!(error.to_string().contains("throttle point"));
        overbooking_pool().admit(usage, 1 << 30).unwrap();
        // The boundary is inclusive.
        let exact = Usage {
            memory_limit_bytes: pool().memory_high(),
            ..Usage::default()
        };
        pool().admit(exact, 1 << 30).unwrap();
        let over = Usage {
            memory_limit_bytes: pool().memory_high() + 1,
            ..exact
        };
        assert!(pool().admit(over, 1 << 30).is_err());
        let config: ResourcePool = serde_json::from_str(
            r#"{"cpu_millis":1000,"memory_bytes":4096,"memory_overbooking":true}"#,
        )
        .unwrap();
        assert!(config.memory_overbooking);
        assert!(
            serde_json::to_value(pool())
                .unwrap()
                .get("memory_overbooking")
                .is_none()
        );
    }
    #[test]
    fn oversubscribed_limits_fit_baselines_and_overhead_counts() {
        let pool = overbooking_pool;
        let mut usage = Usage::default();
        for _ in 0..4 {
            usage.add(resources(), 128 << 20).unwrap();
        }
        pool().admit(usage, 1 << 30).unwrap();
        assert_eq!(usage.cpu_limit_millis, 8000);
        assert_eq!(usage.memory_limit_bytes, (8 << 30) + (512 << 20));
        assert_eq!(usage.memory_request_bytes, 1536 << 20);
        usage.add(resources(), 128 << 20).unwrap();
        assert_eq!(
            code_of(&pool().admit(usage, 1 << 30).unwrap_err()),
            Code::ResourceExhausted
        );
        let mut ram = Usage::default();
        ram.add(
            Resources {
                cpu_request_millis: 1,
                memory_request_bytes: 2 << 30,
                ..resources()
            },
            128 << 20,
        )
        .unwrap();
        assert!(pool().admit(ram, 1 << 30).is_err());
    }
    #[test]
    fn pressure_is_injected_and_threshold_is_inclusive() {
        assert!(pool().admit(Usage::default(), (1 << 30) - 1).is_err());
        pool().admit(Usage::default(), 1 << 30).unwrap();
        assert_eq!(
            parse_mem_available("MemFree: 1 kB\nMemAvailable: 42 kB\n").unwrap(),
            42 * 1024
        );
        for text in [
            "",
            "MemAvailable: -1 kB",
            "MemAvailable: 1 MB",
            "MemAvailable: 18446744073709551615 kB",
        ] {
            assert!(parse_mem_available(text).is_err());
        }
    }
    #[test]
    fn paused_and_uncertain_owned_claim_but_suspended_does_not() {
        for state in ["running", "paused", "creating"] {
            assert!(claims_state(state, false));
        }
        for state in [
            "reserved",
            "suspended",
            "deleted",
            "recovery_required",
            "deleting",
        ] {
            assert!(!claims_state(state, false));
            assert!(claims_state(state, true));
        }
    }
    #[test]
    fn legacy_requests_default_to_limits() {
        let old: Resources = serde_json::from_str(
            r#"{"cpu_millis":2000,"memory_bytes":2147483648,"pids_limit":128}"#,
        )
        .unwrap();
        let mut usage = Usage::default();
        usage.add(old, 0).unwrap();
        assert_eq!(usage.cpu_request_millis, 2000);
        assert_eq!(usage.memory_request_bytes, 2 << 30);
    }
    #[test]
    fn manager_must_stay_outside_pool_even_with_explicit_delegation() {
        let pool = Path::new("/sys/fs/cgroup/service/pool");
        validate_manager_path(Path::new("/sys/fs/cgroup/service/manager"), pool).unwrap();
        assert!(validate_manager_path(pool, pool).is_err());
        assert!(validate_manager_path(&pool.join("manager"), pool).is_err());
    }

    #[test]
    fn startup_capacity_reserves_floor_within_physical_and_ancestor_limits() {
        let total =
            parse_mem_field("MemTotal: 4194304 kB\nMemAvailable: 1 kB", "MemTotal:").unwrap();
        pool().validate_capacity(total, &[]).unwrap();
        pool().validate_capacity(total, &[3 << 30]).unwrap();
        assert!(pool().validate_capacity(total, &[(3 << 30) - 1]).is_err());
        assert!(pool().validate_capacity(2 << 30, &[]).is_err());
        assert!(pool().validate_capacity(1, &[]).is_err());
        assert_eq!(parse_memory_max("max\n").unwrap(), None);
        assert_eq!(parse_memory_max("1234\n").unwrap(), Some(1234));
        assert!(parse_memory_max("-1").is_err());
        assert!(
            ResourcePool {
                minimum_available_bytes: 0,
                ..pool()
            }
            .validate()
            .is_err()
        );
        assert!(
            ResourcePool {
                memory_bytes: 4096,
                ..pool()
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn controls_contain_pool_and_do_not_kill_as_one_oom_group() {
        assert_eq!(
            pool().controls(),
            [
                ("cpu.max", "200000 100000".into()),
                ("memory.max", "2147483648".into()),
                ("memory.high", "1932734464".into()),
                ("memory.swap.max", "0".into()),
                ("memory.oom.group", "0".into())
            ]
        );
        assert_eq!(cpu_shares(1000), 1024);
        assert_eq!(cpu_weight(1000), 39);
        assert_eq!(cpu_weight(2000), 79);
        assert_eq!(cpu_weight(1), 1);
        assert_eq!(cpu_weight(u32::MAX), 10000);
        assert!(serde_json::from_str::<ResourcePool>(r#"{"cpu_millis":1000}"#).is_err());
        assert_eq!(
            serde_json::from_str::<ResourcePool>(r#"{"cpu_millis":1000,"memory_bytes":4096}"#)
                .unwrap()
                .minimum_available_bytes,
            1 << 30
        );
        assert!(
            !serde_json::from_str::<ResourcePool>(r#"{"cpu_millis":1000,"memory_bytes":4096}"#)
                .unwrap()
                .memory_overbooking
        );
        assert!(
            ResourcePool {
                cpu_millis: 0,
                ..pool()
            }
            .validate()
            .is_err()
        );
    }
}
