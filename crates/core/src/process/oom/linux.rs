//! Linux: `/proc/self/oom_score_adj` and the cgroup's OOM kill count.
use std::os::unix::process::CommandExt;
use std::path::Path;

pub(super) const SHELL_PREFIX: &str = "echo 1000 2>/dev/null >/proc/self/oom_score_adj\n";

pub(super) fn prefer(cmd: &mut tokio::process::Command) {
    // SAFETY: runs in the child between fork and exec, and calls only open,
    // write and close, which are async-signal-safe, on a static path. A
    // failure (a read-only /proc) leaves the default and starts the command.
    unsafe {
        cmd.as_std_mut().pre_exec(|| {
            let fd = libc::open(
                c"/proc/self/oom_score_adj".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if fd >= 0 {
                const VALUE: &[u8] = b"1000";
                libc::write(fd, VALUE.as_ptr().cast(), VALUE.len());
                libc::close(fd);
            }
            Ok(())
        });
    }
}

/// From `memory.events` (cgroup v2: `oom_kill` counts kills of processes in
/// the cgroup and below it, by any OOM killer, its own limit's, an ancestor's
/// or the whole machine's) or `memory.oom_control` (cgroup v1). The cgroup is
/// the one `/proc/self/cgroup` names; where that path is not mounted (a
/// container without its own cgroup namespace sees its cgroup at the root of
/// the mount), the mount's root.
pub(super) fn kills() -> Option<u64> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    cgroups.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        let (mount, file) = if controllers.is_empty() {
            ("/sys/fs/cgroup", "memory.events")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.oom_control")
        } else {
            return None;
        };
        let mount = Path::new(mount);
        let own = mount.join(path.trim_start_matches('/'));
        read_count(&own.join(file)).or_else(|| read_count(&mount.join(file)))
    })
}

fn read_count(file: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next()? == "oom_kill").then(|| words.next()?.parse().ok())?
    })
}
