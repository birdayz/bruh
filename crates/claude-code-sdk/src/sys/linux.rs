use std::ffi::CStr;

/// Rename without replacing an existing `to`; the raw result, as `errno` has the cause.
pub(crate) fn rename_noreplace(from: &CStr, to: &CStr) -> libc::c_int {
    unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    }
}

/// The child `waitid` reported, or 0 for none.
pub(crate) fn si_pid(info: &libc::siginfo_t) -> libc::pid_t {
    unsafe { info.si_pid() }
}
