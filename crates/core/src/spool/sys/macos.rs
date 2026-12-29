use std::path::Path;

// A live group alone cannot distinguish PID reuse for a nested command.
pub(crate) const NESTED_RECOVERY: bool = false;

pub(crate) fn supervisor_alive(pgid: i32, _dir: &Path) -> bool {
    crate::process::group_exists(pgid)
}
