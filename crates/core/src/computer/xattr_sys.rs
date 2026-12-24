//! The descriptor-based extended attribute calls, one module per platform.

#[cfg(target_os = "linux")]
mod linux {
    use libc::{c_char, c_int, c_void, size_t, ssize_t};

    pub unsafe fn list(fd: c_int, buf: *mut c_char, len: size_t) -> ssize_t {
        unsafe { libc::flistxattr(fd, buf, len) }
    }
    pub unsafe fn get(fd: c_int, name: *const c_char, buf: *mut c_void, len: size_t) -> ssize_t {
        unsafe { libc::fgetxattr(fd, name, buf, len) }
    }
    pub unsafe fn remove(fd: c_int, name: *const c_char) -> c_int {
        unsafe { libc::fremovexattr(fd, name) }
    }
    pub unsafe fn set(fd: c_int, name: *const c_char, value: *const c_void, len: size_t) -> c_int {
        unsafe { libc::fsetxattr(fd, name, value, len, 0) }
    }
    /// Set this thread's errno, as a failing call would.
    #[cfg(test)]
    pub fn set_errno(errno: c_int) {
        // SAFETY: __errno_location returns this thread's errno slot.
        unsafe { *libc::__errno_location() = errno };
    }
}
#[cfg(target_os = "linux")]
pub(super) use linux::*;

#[cfg(target_os = "macos")]
mod macos {
    use libc::{c_char, c_int, c_void, size_t, ssize_t};

    pub unsafe fn list(fd: c_int, buf: *mut c_char, len: size_t) -> ssize_t {
        unsafe { libc::flistxattr(fd, buf, len, 0) }
    }
    pub unsafe fn get(fd: c_int, name: *const c_char, buf: *mut c_void, len: size_t) -> ssize_t {
        unsafe { libc::fgetxattr(fd, name, buf, len, 0, 0) }
    }
    pub unsafe fn remove(fd: c_int, name: *const c_char) -> c_int {
        unsafe { libc::fremovexattr(fd, name, 0) }
    }
    pub unsafe fn set(fd: c_int, name: *const c_char, value: *const c_void, len: size_t) -> c_int {
        unsafe { libc::fsetxattr(fd, name, value, len, 0, 0) }
    }
    /// Set this thread's errno, as a failing call would.
    #[cfg(test)]
    pub fn set_errno(errno: c_int) {
        // SAFETY: __error returns this thread's errno slot.
        unsafe { *libc::__error() = errno };
    }
}
#[cfg(target_os = "macos")]
pub(super) use macos::*;
