//! The slave side's path. macOS has no `ptsname_r` in libc; its
//! `TIOCPTYGNAME` fills the same 128 bytes.

#[cfg(target_os = "linux")]
mod linux {
    use std::io;

    /// The NUL-terminated path of `master`'s slave, into `name`.
    pub(crate) fn slave_name(
        master: libc::c_int,
        name: &mut [libc::c_char; 128],
    ) -> io::Result<()> {
        let error = unsafe { libc::ptsname_r(master, name.as_mut_ptr(), name.len()) };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(())
    }
}
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "macos")]
mod macos {
    use std::io;

    /// The NUL-terminated path of `master`'s slave, into `name`.
    pub(crate) fn slave_name(
        master: libc::c_int,
        name: &mut [libc::c_char; 128],
    ) -> io::Result<()> {
        if unsafe { libc::ioctl(master, libc::TIOCPTYGNAME as _, name.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
