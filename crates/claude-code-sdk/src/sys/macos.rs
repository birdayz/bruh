use std::ffi::CStr;

/// Rename without replacing an existing `to`; the raw result, as `errno` has the cause.
pub(crate) fn rename_noreplace(from: &CStr, to: &CStr) -> libc::c_int {
    unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) }
}

/// The child `waitid` reported, or 0 for none.
pub(crate) fn si_pid(info: &libc::siginfo_t) -> libc::pid_t {
    info.si_pid
}
