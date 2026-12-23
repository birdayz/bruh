//! macOS: no OOM killer to steer. Memory pressure is met by compression,
//! swap and jetsam, which has no per-process score an unprivileged process
//! can raise for its children; a command's processes keep their defaults.

pub(super) const SHELL_PREFIX: &str = "";

pub(super) fn prefer(_cmd: &mut tokio::process::Command) {}

pub(super) fn below_children() {}

pub(super) fn lower_own_score(_at_most: i32) -> Option<i32> {
    None
}

pub(super) fn kills() -> Option<u64> {
    None
}
