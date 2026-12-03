//! What `bruh-sandbox-hostd`'s Firecracker runtime tells `bruh-sandbox-guestd`
//! when it boots a microVM: a [`BootConfig`] on a read-only config drive, and
//! the vsock ports the guest serves. Shared so both daemons agree on the
//! format; hostd's README ("Firecracker runtime") describes the boot.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// The guest's vsock port for `GuestService` (h2c, as on the Unix socket).
pub const GUEST_PORT: u32 = 1024;
/// init's control port: one request line per connection (below).
pub const CONTROL_PORT: u32 = 1025;
/// The host's port a booted guest connects to (CID 2) once `serve`
/// listens, and writes [`READY`]: Firecracker forwards it to hostd's
/// `<vsock socket>_1026`.
pub const READY_PORT: u32 = 1026;
pub const READY: &[u8] = b"R";
/// The host's vsock CID.
pub const HOST_CID: u32 = 2;
/// Stop everything and power off.
pub const SHUTDOWN: &[u8] = b"shutdown\n";
/// Sync and freeze the root filesystem; answered [`FROZEN`] and held until
/// [`THAW`], the connection closing or [`FREEZE_LIMIT`].
pub const FREEZE: &[u8] = b"freeze\n";
pub const FROZEN: &[u8] = b"frozen\n";
pub const THAW: &[u8] = b"thaw\n";
pub const THAWED: &[u8] = b"thawed\n";
pub const FREEZE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
/// `reconfigure ` and a JSON [`BootConfig`]: a restored guest's new
/// identity. Answered [`OK`].
pub const RECONFIGURE: &[u8] = b"reconfigure ";
/// A fresh guest-memory probe: this prefix, a 32-character lowercase hex
/// nonce, then a newline. The reply is one JSON [`MemoryStats`] line carrying
/// that nonce, collected after receiving the request; never cached VMM stats.
pub const MEMORY_STATS: &[u8] = b"memory-stats ";
pub const OK: &[u8] = b"ok\n";
/// The config drive's first bytes; the rest is JSON, then zero padding.
pub const MAGIC: &[u8] = b"BRUH-BOOT-V1\n";
/// Upper bound on a config drive.
pub const LIMIT: usize = 1024 * 1024;

/// Fresh kernel memory observations from the guest's root control port.
/// Counts are bytes except `major_faults`, the cumulative `/proc/vmstat`
/// `pgmajfault` counter. The caller uses its request-start monotonic time for
/// freshness; neither guest wall clock nor cached Firecracker stats suffice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryStats {
    pub nonce: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub major_faults: u64,
}

fn validate_memory_nonce(nonce: &str) -> Result<()> {
    ensure!(
        nonce.len() == 32
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid memory-probe nonce"
    );
    Ok(())
}

pub fn memory_stats_request(nonce: &str) -> Result<Vec<u8>> {
    validate_memory_nonce(nonce)?;
    let mut request = MEMORY_STATS.to_vec();
    request.extend_from_slice(nonce.as_bytes());
    request.push(b'\n');
    Ok(request)
}

impl MemoryStats {
    pub fn from_json(bytes: &[u8], expected_nonce: &str) -> Result<Self> {
        ensure!(bytes.len() <= LIMIT, "oversized guest memory response");
        validate_memory_nonce(expected_nonce)?;
        let stats: Self = serde_json::from_slice(bytes).context("decode guest memory response")?;
        stats.validate(expected_nonce)?;
        Ok(stats)
    }

    fn validate(&self, expected_nonce: &str) -> Result<()> {
        validate_memory_nonce(&self.nonce)?;
        ensure!(
            self.nonce == expected_nonce,
            "guest memory response nonce mismatch"
        );
        ensure!(
            self.total_bytes > 0 && self.available_bytes <= self.total_bytes,
            "invalid guest memory counters"
        );
        Ok(())
    }

    pub fn to_line(&self) -> Result<Vec<u8>> {
        self.validate(&self.nonce)?;
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootConfig {
    pub hostname: String,
    /// `NAME=value`, the workload's environment (also init's).
    pub environment: Vec<String>,
    /// FULL networking; `None`: loopback only.
    pub network: Option<Network>,
    /// Start a Docker engine; `Some(0)` keeps its store on disk, nonzero is a
    /// tmpfs of that many bytes.
    pub docker: Option<u64>,
    pub guest_port: u32,
    pub control_port: u32,
    /// The host's wall clock (nanoseconds since the epoch) when sent: a
    /// restored guest's clock stopped while it was saved. 0: leave it.
    #[serde(default)]
    pub realtime_ns: u64,
    /// Where to report readiness on the host ([`READY_PORT`]); 0: nowhere.
    #[serde(default)]
    pub ready_port: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// `eth0`'s MAC (the port passes no other), address and prefix length.
    pub mac: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    /// Bind-mounted read-only at /etc/resolv.conf.
    pub resolv_conf: String,
}

impl BootConfig {
    /// The drive's bytes: magic, JSON, newline, zeros up to a multiple of 512
    /// (virtio-blk exposes whole sectors only).
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, self)?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= LIMIT, "boot config exceeds {LIMIT} bytes");
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        Ok(bytes)
    }

    /// A [`RECONFIGURE`] request's line.
    pub fn reconfigure_request(&self) -> Result<Vec<u8>> {
        let mut line = RECONFIGURE.to_vec();
        serde_json::to_writer(&mut line, self)?;
        line.push(b'\n');
        Ok(line)
    }

    /// The JSON of a [`RECONFIGURE`] request, validated.
    pub fn from_json(json: &[u8]) -> Result<Self> {
        let config: Self = serde_json::from_slice(json).context("decode a boot config")?;
        config.validate()?;
        Ok(config)
    }

    /// The inverse of [`BootConfig::encode`]; `None` when the bytes are not a
    /// config drive at all (no magic).
    pub fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        let Some(rest) = bytes.strip_prefix(MAGIC) else {
            return Ok(None);
        };
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        let config: Self =
            serde_json::from_slice(&rest[..end]).context("decode the microVM boot config")?;
        config.validate()?;
        Ok(Some(config))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.hostname.is_empty()
                && self.hostname.len() <= 63
                && self
                    .hostname
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid hostname {:?}",
            self.hostname
        );
        for entry in &self.environment {
            ensure!(
                entry.split_once('=').is_some_and(|(k, _)| !k.is_empty()) && !entry.contains('\0'),
                "invalid environment entry"
            );
        }
        if let Some(network) = &self.network {
            ensure!(
                (1..=30).contains(&network.prefix),
                "invalid prefix length {}",
                network.prefix
            );
            network.mac_bytes()?;
        }
        ensure!(
            self.guest_port != self.control_port,
            "guest and control ports must differ"
        );
        Ok(())
    }
}

impl Network {
    pub fn mac_bytes(&self) -> Result<[u8; 6]> {
        let mut bytes = [0; 6];
        let parts: Vec<&str> = self.mac.split(':').collect();
        ensure!(parts.len() == 6, "invalid MAC {:?}", self.mac);
        for (byte, part) in bytes.iter_mut().zip(parts) {
            ensure!(part.len() == 2, "invalid MAC {:?}", self.mac);
            *byte = u8::from_str_radix(part, 16).context("invalid MAC")?;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> BootConfig {
        BootConfig {
            hostname: "bruh-2ad32506".into(),
            environment: vec!["PATH=/usr/bin:/bin".into(), "HOME=/home/agent".into()],
            network: Some(Network {
                mac: "02:aa:bb:cc:dd:0e".into(),
                address: Ipv4Addr::new(10, 88, 0, 2),
                prefix: 16,
                gateway: Ipv4Addr::new(10, 88, 0, 1),
                resolv_conf: "nameserver 1.1.1.1\n".into(),
            }),
            docker: None,
            guest_port: GUEST_PORT,
            control_port: CONTROL_PORT,
            realtime_ns: 0,
            ready_port: READY_PORT,
        }
    }

    #[test]
    fn fresh_memory_probe_is_nonce_bound_and_validated() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            memory_stats_request(nonce).unwrap(),
            format!("memory-stats {nonce}\n").as_bytes()
        );
        let stats = MemoryStats {
            nonce: nonce.into(),
            total_bytes: 1 << 30,
            available_bytes: 512 << 20,
            major_faults: 17,
        };
        assert_eq!(
            MemoryStats::from_json(&stats.to_line().unwrap(), nonce).unwrap(),
            stats
        );
        assert!(
            MemoryStats::from_json(
                &stats.to_line().unwrap(),
                "1123456789abcdef0123456789abcdef"
            )
            .is_err()
        );
        for invalid in [
            "",
            "short",
            "0123456789abcdef0123456789abcdeF",
            "0123456789abcdef0123456789abcde\n",
        ] {
            assert!(memory_stats_request(invalid).is_err());
        }
        let mut bad = stats.clone();
        bad.available_bytes = bad.total_bytes + 1;
        assert!(bad.to_line().is_err());
        bad.total_bytes = 0;
        bad.available_bytes = 0;
        assert!(bad.to_line().is_err());
        assert!(MemoryStats::from_json(b"{}", nonce).is_err());
        assert!(MemoryStats::from_json(b"error unknown control request\n", nonce).is_err());
        assert!(MemoryStats::from_json(&vec![b' '; LIMIT + 1], nonce).is_err());
    }

    #[test]
    fn a_drive_round_trips_in_whole_sectors() {
        let bytes = config().encode().unwrap();
        assert_eq!(bytes.len() % 512, 0);
        assert!(bytes.starts_with(MAGIC));
        assert_eq!(BootConfig::decode(&bytes).unwrap(), Some(config()));
        // A drive read whole: trailing sectors of zeros.
        let mut padded = bytes.clone();
        padded.extend([0; 4096]);
        assert_eq!(BootConfig::decode(&padded).unwrap(), Some(config()));
    }

    #[test]
    fn other_drives_and_bad_configs_are_told_apart() {
        assert_eq!(BootConfig::decode(&[0; 1024]).unwrap(), None);
        assert_eq!(BootConfig::decode(b"\x53\xef ext4").unwrap(), None);
        let mut bad = MAGIC.to_vec();
        bad.extend(b"{\"hostname\":");
        assert!(BootConfig::decode(&bad).is_err());
        let mut invalid = config();
        invalid.hostname = "a b".into();
        assert!(BootConfig::decode(&invalid.encode().unwrap()).is_err());
        let mut ports = config();
        ports.control_port = GUEST_PORT;
        assert!(ports.validate().is_err());
        let mut mac = config();
        mac.network.as_mut().unwrap().mac = "02:aa".into();
        assert!(mac.validate().is_err());
        assert_eq!(
            config().network.unwrap().mac_bytes().unwrap(),
            [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x0e]
        );
    }
}
