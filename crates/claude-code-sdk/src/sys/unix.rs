use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(crate) fn executable(path: &Path) -> bool {
    path.is_file()
        && CString::new(path.as_os_str().as_bytes()).is_ok_and(|name| {
            // Match the bridge's access(X_OK), including when a file is executable
            // only for a different user. The C string lives through the call.
            unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
        })
}
