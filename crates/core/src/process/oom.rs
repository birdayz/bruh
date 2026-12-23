//! Who the out-of-memory killer takes: a tool's processes before bruh.
//!
//! When a command exhausts the memory of the machine or of bruh's cgroup (a
//! container's limit, a systemd unit's `MemoryMax`), the kernel's OOM killer
//! picks the process with the highest badness: roughly its memory use plus
//! `oom_score_adj`. A command and bruh are in the same cgroup, so without a
//! hint a large bruh can be picked instead of, or right after, the command
//! that used the memory, and the session ends with it.
//!
//! On Linux every child bruh starts for work — `bash` commands and their
//! supervisor, script child processes, MCP stdio servers, everything
//! [`super::isolate`] prepares — sets its own `oom_score_adj` to the maximum,
//! 1000, before it executes, and what it starts inherits that. Raising one's
//! own score needs no privilege. bruh keeps the value it was given: lowering
//! its own would need `CAP_SYS_RESOURCE`. With 1000 a child's badness is at
//! least the whole memory it may use, more than bruh's can be, so the killer
//! takes every tool process before bruh. On macOS there is no such killer to
//! steer (memory pressure is handled by jetsam and swap), and this is a no-op.
//!
//! [`kills`] reads how many processes of bruh's cgroup the OOM killer has
//! killed, so a command that ended badly while that count rose can say it
//! probably ran out of memory. See `docs/specs/lifecycle.md`.

/// Make `cmd`'s process, and everything it starts, the OOM killer's first
/// choice over bruh. Call before spawning.
///
/// On Linux this runs code in the child before it executes, which makes the
/// standard library fork rather than `posix_spawn`: the child of a large
/// process takes longer to reach `exec`, and holds copies of every
/// descriptor bruh has open until it does. A child that is a shell anyway can
/// start its script with [`SHELL_PREFIX`] instead.
pub fn prefer(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    sys::prefer(cmd);
    cmd
}

/// POSIX shell that does what [`prefer`] does, from inside the shell, for the
/// rest of the script and everything it starts. Empty where [`prefer`] does
/// nothing.
pub const SHELL_PREFIX: &str = sys::SHELL_PREFIX;

/// For tests: lower this process's own `oom_score_adj` as far as an
/// unprivileged process may (to the minimum it inherited), when that ends at
/// `at_most` or below, and return the new score. `None` where it cannot get
/// there, or where there are no scores. A test that checks children are
/// raised to 1000 must start below 1000: a test run from a bruh command
/// inherits 1000 and would pass with nothing raising anything.
#[doc(hidden)]
pub fn lower_own_score(at_most: i32) -> Option<i32> {
    sys::lower_own_score(at_most)
}

/// How many processes of bruh's cgroup (and the cgroups below it, where
/// commands run) the OOM killer has killed so far; `None` when this platform
/// or this machine cannot say.
pub fn kills() -> Option<u64> {
    sys::kills()
}

/// How many OOM kills happened since `before` (a [`kills`] taken earlier).
pub fn kills_since(before: Option<u64>) -> u64 {
    match (before, kills()) {
        (Some(before), Some(now)) => now.saturating_sub(before),
        _ => 0,
    }
}

/// Why a command that did not succeed ended, from its shell's exit `code` or
/// the `signal` that killed it, and the OOM kills seen while it ran.
///
/// SIGKILL is named, both as a signal and as the status 137 (128 + 9) a shell
/// reports for a command killed by it: it is what the OOM killer sends, and a
/// bare "killed" leaves the model guessing. With OOM kills, the label says the
/// command likely ran out of memory, whatever its status: a build whose
/// compiler was killed exits with its own code.
pub fn ending(code: Option<i32>, signal: Option<i32>, oom_kills: u64) -> String {
    let sigkill = super::KILL;
    let mut label = match (code, signal) {
        (Some(code), _) if code == 128 + sigkill => format!("exit {code}, killed by SIGKILL"),
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => match crate::process_run::signal_name(signal) {
            Some(name) => format!("killed by {name}"),
            None => format!("killed by signal {signal}"),
        },
        (None, None) => "killed by signal".to_owned(),
    };
    if oom_kills > 0 {
        let processes = if oom_kills == 1 {
            "process"
        } else {
            "processes"
        };
        label.push_str(&format!(
            "; likely out of memory: the kernel's OOM killer killed {oom_kills} {processes} \
             while it ran"
        ));
    }
    label
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as sys;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as sys;

#[cfg(test)]
mod tests;
