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
//! own score needs no privilege, and neither does lowering it again, down to
//! the minimum it inherited (below that needs `CAP_SYS_RESOURCE`). bruh keeps
//! the value it was given, except one of 1000: a bruh started by a bruh
//! command inherits its children's score, and would tie with them and lose by
//! size, so before it starts its first child it lowers its own to 500
//! ([`below_children`]): below its children, and still above the bruh that
//! started it, for which it is one more tool process. One level only: a bruh
//! started under a nested bruh goes to 500 too, and ties with it. With 1000 a
//! child's badness is at least the whole memory it may use, more than bruh's
//! can be, so the killer takes every tool process before bruh. On macOS there
//! is no such killer to steer (memory pressure is handled by jetsam and swap),
//! and this is a no-op.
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
    below_children();
    sys::prefer(cmd);
    cmd
}

/// Rank this process below the children [`prefer`] and [`SHELL_PREFIX`]
/// raise: when it runs at their score, which a bruh started by a bruh command
/// inherits, lower its own to 500, once: between the outer bruh and its own
/// children. Where the inherited minimum is above 500, as low as it allows.
/// Any other score is left as it was given. Called by [`prefer`]; a caller
/// that uses [`SHELL_PREFIX`] calls it before spawning.
pub fn below_children() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(sys::below_children);
}

/// POSIX shell that does what [`prefer`] does, from inside the shell, for the
/// rest of the script and everything it starts. Empty where [`prefer`] does
/// nothing.
pub const SHELL_PREFIX: &str = sys::SHELL_PREFIX;

/// Lower this process's own `oom_score_adj` as far as an unprivileged
/// process may (to the minimum it inherited, rounded up to the next of 0,
/// 100, …, `at_most`), when that ends at `at_most` or below, and return the
/// new score. `None` where it cannot get there, or where there are no
/// scores. [`below_children`] relies on it as its fallback, with the steps
/// `docs/specs/lifecycle.md` describes. Tests that check children are raised
/// to 1000 call it to skip where 1000 is the minimum they inherited: there a
/// child reading 1000 proves nothing.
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

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as sys;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::{NESTED_SCORE, at_childrens_score};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as sys;

#[cfg(test)]
mod tests;
