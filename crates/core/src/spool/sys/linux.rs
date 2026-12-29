use std::path::Path;

pub(crate) const NESTED_RECOVERY: bool = true;

/// The group leader must still name this exact spool as an argument.
pub(crate) fn supervisor_alive(pgid: i32, dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if pgid <= 1 || unsafe { libc::getpgid(pgid) } != pgid {
        return false;
    }
    std::fs::read(format!("/proc/{pgid}/cmdline")).is_ok_and(|argv| {
        let dir = dir.as_os_str().as_bytes();
        argv.split(|&byte| byte == 0).any(|arg| arg == dir)
    })
}
