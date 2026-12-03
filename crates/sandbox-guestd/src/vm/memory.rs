//! Fresh, bounded-format memory observations for the host's balloon policy.
//! No cache or guest wall clock: a reply is collected after its nonce arrives.
use anyhow::{Context, Result, ensure};
use bruh_sandbox_api::vm::{MemoryStats, memory_stats_request};

pub(super) fn reply(request: &[u8]) -> Result<Vec<u8>> {
    let nonce = std::str::from_utf8(request)
        .context("non-UTF-8 memory-probe nonce")?
        .strip_suffix('\n')
        .context("unterminated memory probe")?;
    // Validate before reading procfs, including embedded whitespace/newlines.
    memory_stats_request(nonce)?;
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let vmstat = std::fs::read_to_string("/proc/vmstat")?;
    parse(nonce, &meminfo, &vmstat)?.to_line()
}

fn kib_field(text: &str, name: &str) -> Result<u64> {
    let mut values = text.lines().filter_map(|line| line.strip_prefix(name));
    let value = values.next().with_context(|| format!("missing {name}"))?;
    ensure!(values.next().is_none(), "duplicate {name}");
    let mut parts = value.split_whitespace();
    let kib: u64 = parts.next().context("missing memory count")?.parse()?;
    ensure!(
        parts.next() == Some("kB") && parts.next().is_none(),
        "invalid units for {name}"
    );
    kib.checked_mul(1024).context("guest memory count overflow")
}

fn major_faults(text: &str) -> Result<u64> {
    let mut values = text.lines().filter_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next() == Some("pgmajfault")).then_some(parts)
    });
    let mut parts = values.next().context("missing pgmajfault")?;
    ensure!(values.next().is_none(), "duplicate pgmajfault");
    let value = parts.next().context("missing major-fault count")?.parse()?;
    ensure!(parts.next().is_none(), "invalid major-fault counter");
    Ok(value)
}

fn parse(nonce: &str, meminfo: &str, vmstat: &str) -> Result<MemoryStats> {
    let stats = MemoryStats {
        nonce: nonce.into(),
        total_bytes: kib_field(meminfo, "MemTotal:")?,
        available_bytes: kib_field(meminfo, "MemAvailable:")?,
        major_faults: major_faults(vmstat)?,
    };
    // Shared validation also rejects available > total, zero RAM, and bad nonces.
    stats.to_line()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const MEM: &str = "MemTotal:       1048576 kB\nMemFree: 1 kB\nMemAvailable: 524288 kB\n";
    const VM: &str = "pgfault 200\npgmajfault 17\npgmajfault_other 99\n";

    #[test]
    fn reads_available_memory_in_bytes_and_major_faults_without_guessing() {
        let stats = parse(NONCE, MEM, VM).unwrap();
        assert_eq!(stats.total_bytes, 1 << 30);
        assert_eq!(stats.available_bytes, 512 << 20);
        assert_eq!(stats.major_faults, 17);
        assert_eq!(stats.nonce, NONCE);
        assert_eq!(
            MemoryStats::from_json(&stats.to_line().unwrap(), NONCE).unwrap(),
            stats
        );
    }

    #[test]
    fn malformed_or_missing_memory_fields_fail_closed() {
        for bad in [
            "MemTotal: 1 kB\n",
            "MemAvailable: 1 kB\n",
            "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
            "MemTotal: 1 kB\nMemAvailable: 2 kB\n",
            "MemTotal: 2 MB\nMemAvailable: 1 kB\n",
            "MemTotal: 2 kB extra\nMemAvailable: 1 kB\n",
            "MemTotal: -1 kB\nMemAvailable: 1 kB\n",
            "MemTotal: 18446744073709551615 kB\nMemAvailable: 1 kB\n",
            "MemTotal: 2 kB\nMemTotal: 2 kB\nMemAvailable: 1 kB\n",
        ] {
            assert!(parse(NONCE, bad, VM).is_err(), "{bad}");
        }
    }

    #[test]
    fn invalid_fault_counters_and_requests_fail_closed() {
        for bad in [
            "",
            "pgmajfault -1\n",
            "pgmajfault 1 extra\n",
            "pgmajfault 1\npgmajfault 2\n",
        ] {
            assert!(parse(NONCE, MEM, bad).is_err(), "{bad}");
        }
        assert!(parse("bad", MEM, VM).is_err());
        assert!(reply(b"invalid\n").is_err());
        assert!(reply(b"0123456789abcdef0123456789abcdef").is_err());
        assert!(reply(b"0123456789abcdef0123456789abcdef\nextra\n").is_err());
    }
}
