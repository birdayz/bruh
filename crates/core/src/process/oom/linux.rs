//! Linux: `/proc/self/oom_score_adj` and the cgroup's OOM kill count.
use std::os::unix::process::CommandExt;
use std::path::Path;

/// The `oom_score_adj` a child sets for itself, the most killable there is:
/// one literal for both the shell and the pre-exec writer.
macro_rules! child_score {
    () => {
        "1000"
    };
}

pub(super) const SHELL_PREFIX: &str = concat!(
    "echo ",
    child_score!(),
    " 2>/dev/null >/proc/self/oom_score_adj\n"
);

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
                const VALUE: &[u8] = child_score!().as_bytes();
                libc::write(fd, VALUE.as_ptr().cast(), VALUE.len());
                libc::close(fd);
            }
            Ok(())
        });
    }
}

/// Where a bruh started at its children's score goes: between the outer
/// bruh (which keeps the score it was given, normally 0 or a service's) and
/// its own children at 1000. The kernel's badness is roughly
/// `rss + adj × memory / 1000`, so at 500 the nested bruh stays below its
/// children unless it holds half the memory, and above an outer bruh at 0
/// unless that one does. Lowering all the way would tie it with the outer
/// bruh, which would then be killed for its size instead of its own tool.
/// One level only: a bruh started under a nested bruh also goes to 500 and
/// ties with it.
pub(crate) const NESTED_SCORE: i32 = 500;

pub(super) fn below_children() {
    const PATH: &str = "/proc/self/oom_score_adj";
    let at_children =
        std::fs::read_to_string(PATH).is_ok_and(|score| score.trim() == child_score!());
    // Refused only where the inherited minimum is above it: then as low as
    // that minimum allows, still below the children.
    if at_children && std::fs::write(PATH, NESTED_SCORE.to_string()).is_err() {
        let _ = lower_own_score(999);
    }
}

/// For tests: run the test `name` alone in a fresh copy of this test binary
/// that starts at the children's score, 1000, as a bruh started by a bruh
/// command does. True in the copy: run the test's body. False in the
/// parent, which has already run the copy and asserted it passed, or skipped
/// it where the copy could not get to [`NESTED_SCORE`] (an inherited minimum
/// above it, where the nested score is another).
#[cfg(test)]
pub(crate) fn at_childrens_score(name: &str) -> bool {
    starting_at(child_score!(), name)
}

/// For tests: as [`at_childrens_score`], with the copy starting at `score`
/// (after checking it could also go to 500).
#[cfg(test)]
pub(crate) fn starting_at(score: &str, name: &str) -> bool {
    const HELPER: &str = "BRUH_TEST_OOM_AT_CHILDREN";
    if std::env::var_os(HELPER).is_some() {
        return true;
    }
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "echo {NESTED_SCORE} 2>/dev/null > /proc/self/oom_score_adj || exit 77; \
             echo \"$1\" > /proc/self/oom_score_adj && shift && exec \"$@\""
        ))
        .arg("sh")
        .arg(score)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(HELPER, "1")
        .output()
        .unwrap();
    if output.status.code() == Some(77) {
        eprintln!("skipped: this process cannot set its oom_score_adj to {NESTED_SCORE}");
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

pub(super) fn lower_own_score(at_most: i32) -> Option<i32> {
    const PATH: &str = "/proc/self/oom_score_adj";
    // Below the inherited minimum the kernel refuses (EACCES); the first
    // value it accepts is that minimum, rounded up to a step.
    let _ = (0..=at_most)
        .step_by(100)
        .chain([at_most])
        .find(|value| std::fs::write(PATH, value.to_string()).is_ok());
    let score: i32 = std::fs::read_to_string(PATH).ok()?.trim().parse().ok()?;
    (score <= at_most).then_some(score)
}

/// From `memory.events` (cgroup v2: `oom_kill` counts kills of processes in
/// the cgroup and below it, by any OOM killer, its own limit's, an ancestor's
/// or the whole machine's) or `memory.oom_control` (cgroup v1). The cgroup is
/// the one `/proc/self/cgroup` names; where that path is not mounted (a
/// container without its own cgroup namespace sees its cgroup at the root of
/// the mount), the mount's root.
pub(super) fn kills() -> Option<u64> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    kills_in(Path::new("/sys/fs/cgroup"), &cgroups)
}

/// [`kills`] for the cgroup hierarchy mounted at `root` and the
/// `/proc/self/cgroup` text `cgroups`.
pub(super) fn kills_in(root: &Path, cgroups: &str) -> Option<u64> {
    cgroups.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        let (mount, file) = if controllers.is_empty() {
            (root.to_path_buf(), "memory.events")
        } else if controllers.split(',').any(|c| c == "memory") {
            (root.join("memory"), "memory.oom_control")
        } else {
            return None;
        };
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
