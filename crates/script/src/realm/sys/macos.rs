//! macOS: sysctl(3), the Mach host and task statistics, and getifaddrs'
//! AF_LINK entries, as libuv's darwin.c and bsd-ifaddrs.c read them.
// The Mach calls are deprecated in `libc` in favour of the `mach2` crate;
// these few are stable system interfaces.
#![allow(deprecated)]
use std::mem::{size_of, zeroed};

/// `sysctl(3)` of a fixed-size value by MIB.
fn sysctl<T: Copy>(mib: &mut [libc::c_int]) -> std::io::Result<T> {
    // SAFETY: `value` is plain data of the size passed; sysctl fills it.
    let mut value: T = unsafe { zeroed() };
    let mut size = size_of::<T>();
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            (&mut value as *mut T).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(value)
}

/// `sysctlbyname(3)` into a buffer of `N` bytes: the bytes it wrote.
fn sysctl_bytes<const N: usize>(name: &std::ffi::CStr) -> std::io::Result<Vec<u8>> {
    let mut buf = [0u8; N];
    let mut size = N;
    // SAFETY: `buf` is valid for `size` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(buf[..size.min(N)].to_vec())
}

/// `uv_loadavg`.
pub(crate) fn loadavg() -> Vec<f64> {
    let mut avg = [0f64; 3];
    // SAFETY: `avg` holds three doubles.
    unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
    avg.to_vec()
}

/// `uv_uptime`: seconds since `kern.boottime`.
pub(crate) fn uptime() -> Result<f64, i32> {
    let boot: libc::timeval =
        sysctl(&mut [libc::CTL_KERN, libc::KERN_BOOTTIME]).map_err(crate::realm::os::io_code)?;
    // SAFETY: time with a null pointer only returns the time.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    Ok((now - boot.tv_sec) as f64)
}

/// `uv_get_total_memory`: `hw.memsize`.
pub(crate) fn total_memory() -> f64 {
    sysctl::<u64>(&mut [libc::CTL_HW, libc::HW_MEMSIZE]).map_or(0.0, |bytes| bytes as f64)
}

/// `uv_get_free_memory`: the host's free pages.
pub(crate) fn free_memory() -> f64 {
    // SAFETY: plain data; host_statistics64 fills up to `count` words of it.
    let mut info: libc::vm_statistics64 = unsafe { zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let r = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            (&mut info as *mut libc::vm_statistics64).cast(),
            &mut count,
        )
    };
    if r != libc::KERN_SUCCESS {
        return 0.0;
    }
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as f64;
    f64::from(info.free_count) * page
}

/// `uv_cpu_info`: each CPU's model (`machdep.cpu.brand_string`), then its
/// speed in MHz and its user, nice, sys, idle and irq times in milliseconds.
/// The speed is `hw.cpufrequency`'s, which Apple silicon does not report
/// (libuv asks IOKit there); it is 0 then.
pub(crate) fn cpu_info() -> Result<Vec<(String, [f64; 6])>, i32> {
    let model =
        sysctl_bytes::<512>(c"machdep.cpu.brand_string").map_err(crate::realm::os::io_code)?;
    let model =
        String::from_utf8_lossy(model.split(|&b| b == 0).next().unwrap_or_default()).into_owned();
    let speed = sysctl_bytes::<8>(c"hw.cpufrequency")
        .ok()
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map_or(0, u64::from_ne_bytes);
    let mut count: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut words: libc::mach_msg_type_number_t = 0;
    // SAFETY: the out parameters are valid; the kernel allocates `info`.
    let r = unsafe {
        libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut count,
            &mut info,
            &mut words,
        )
    };
    if r != libc::KERN_SUCCESS {
        return Err(-libc::EINVAL);
    }
    // SAFETY: sysconf has no preconditions.
    let multiplier = 1000 / unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    // SAFETY: host_processor_info returned `count` load records at `info`.
    let loads = unsafe {
        std::slice::from_raw_parts(info as *const libc::processor_cpu_load_info, count as usize)
    };
    let list = loads
        .iter()
        .map(|load| {
            let ms = |state: libc::c_int| {
                (u64::from(load.cpu_ticks[state as usize]) * multiplier) as f64
            };
            (
                model.clone(),
                [
                    (speed / 1_000_000) as f64,
                    ms(libc::CPU_STATE_USER),
                    ms(libc::CPU_STATE_NICE),
                    ms(libc::CPU_STATE_SYSTEM),
                    ms(libc::CPU_STATE_IDLE),
                    0.0,
                ],
            )
        })
        .collect();
    // SAFETY: `info` is the kernel's allocation of `words` integers, unused from here.
    unsafe {
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            words as libc::vm_size_t * size_of::<libc::integer_t>(),
        )
    };
    Ok(list)
}

/// The hardware address of a link-layer entry of getifaddrs' list (an
/// AF_LINK `sockaddr_dl`, whose address follows the interface name in
/// `sdl_data`); None for an address entry. `ifa_addr` is not null.
pub(crate) fn link_address(ent: &libc::ifaddrs) -> Option<[u8; 6]> {
    // SAFETY: the caller checked `ifa_addr`; an AF_LINK address is a
    // sockaddr_dl of `sdl_len` bytes, and nothing past that is read.
    unsafe {
        if (*ent.ifa_addr).sa_family as libc::c_int != libc::AF_LINK {
            return None;
        }
        let dl = ent.ifa_addr as *const libc::sockaddr_dl;
        let data = std::ptr::addr_of!((*dl).sdl_data) as *const u8;
        let start = data.offset_from(dl as *const u8) as usize + usize::from((*dl).sdl_nlen);
        let len = usize::from((*dl).sdl_alen)
            .min(6)
            .min(usize::from((*dl).sdl_len).saturating_sub(start));
        let mut mac = [0; 6];
        std::ptr::copy_nonoverlapping((dl as *const u8).add(start), mac.as_mut_ptr(), len);
        Some(mac)
    }
}

/// Whether interface `name` belongs to link `link`: on macOS an address entry
/// and its link entry have the same name.
pub(crate) fn same_link(name: &[u8], link: &[u8]) -> bool {
    name == link
}

/// `uv_resident_set_memory`: the task's resident size. A libuv error code
/// (negative) when the task cannot be asked.
pub(crate) fn rss() -> f64 {
    // SAFETY: plain data; task_info fills up to `count` words of it.
    let mut info: libc::mach_task_basic_info = unsafe { zeroed() };
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    let r = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            (&mut info as *mut libc::mach_task_basic_info).cast(),
            &mut count,
        )
    };
    if r != libc::KERN_SUCCESS {
        return f64::from(crate::realm::uv_errors::from_errno(libc::EINVAL));
    }
    info.resident_size as f64
}

/// The process's file mode creation mask, read without changing it. macOS
/// has no query that only reads it (Linux has /proc/self/status), and
/// `umask(2)` reads only by writing, which would race every thread of bruh;
/// so a forked child, which inherits the mask, reads it there and reports it
/// through a pipe.
pub(crate) fn umask() -> Option<u32> {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut fds = [0; 2];
    // SAFETY: `fds` holds two descriptors for pipe to fill.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: pipe returned two descriptors this function now owns.
    let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&reader, &writer] {
        // SAFETY: fcntl on a descriptor this function owns.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: the child calls only async-signal-safe functions (umask,
    // write, _exit) before it exits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            let mask = (libc::umask(0) as u32).to_ne_bytes();
            libc::write(writer.as_raw_fd(), mask.as_ptr().cast(), mask.len());
            libc::_exit(0);
        }
    }
    drop(writer);
    if pid < 0 {
        return None;
    }
    let mut mask = [0u8; 4];
    let read = std::fs::File::from(reader).read_exact(&mut mask);
    let mut status = 0;
    // SAFETY: waits for the child forked above.
    while unsafe { libc::waitpid(pid, &mut status, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
    read.ok().map(|()| u32::from_ne_bytes(mask))
}
