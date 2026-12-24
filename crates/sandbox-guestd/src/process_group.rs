//! Killing a process group initiates cleanup; it does not acknowledge it.
//!
//! A terminal process leads its own session, and a job-control shell in it
//! puts each job into a process group of its own. Such a group is owned by the
//! whole session: killing and draining cover every process whose session is
//! the leader's, not just the leader's process group.
use std::time::Duration;

#[cfg(test)]
#[derive(Clone)]
struct Hooks {
    kill: std::sync::Arc<dyn Fn(u32, bool) + Send + Sync>,
    live: std::sync::Arc<dyn Fn(u32, bool) -> bool + Send + Sync>,
}

pub(super) struct ProcessGroup {
    /// The leader's PID: its process group, and with `session` its session.
    pub(super) id: u32,
    pub(super) session: bool,
    #[cfg(test)]
    hooks: Option<Hooks>,
}
impl ProcessGroup {
    pub(super) fn new(id: u32) -> Self {
        Self {
            id,
            session: false,
            #[cfg(test)]
            hooks: None,
        }
    }
    pub(super) fn session(id: u32) -> Self {
        Self {
            id,
            session: true,
            #[cfg(test)]
            hooks: None,
        }
    }
    /// Give up ownership without killing: a leader that exited on its own
    /// leaves its background processes running.
    pub(super) fn release(self) {
        std::mem::forget(self);
    }
    pub(super) fn kill(&self) {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            (hooks.kill)(self.id, self.session);
            return;
        }
        kill_group(self.id, self.session);
    }
    pub(super) async fn drain(self) {
        loop {
            let (id, session) = (self.id, self.session);
            #[cfg(test)]
            let hooks = self.hooks.clone();
            // /proc is synchronous filesystem work too: do not stall the
            // daemon's async runtime while proving drainage.
            let live = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(hooks) = hooks {
                    (hooks.kill)(id, session);
                    return (hooks.live)(id, session);
                }
                kill_group(id, session);
                live(id, session)
            })
            .await;
            if matches!(live, Ok(false)) {
                // Proven empty: release so Drop does not kill a reused PID/PGID.
                self.release();
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

fn kill_group(id: u32, session: bool) {
    if id <= 1 {
        return;
    }
    unsafe {
        libc::kill(-(id as i32), libc::SIGKILL);
    }
    if session {
        for pid in members(id) {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
}

/// PIDs in `session`, from /proc. Best effort: `live` is the proof.
fn members(session: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let (_, sid, _) = state(&entry.path()).ok()?;
            (sid == session).then_some(pid)
        })
        .collect()
}

fn live(group: u32, session: bool) -> bool {
    // A group which no longer exists needs no /proc scan. All other failures
    // fail closed: inability to prove drainage must not open the drain fence.
    if !session
        && unsafe { libc::kill(-(group as i32), 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return false;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let (pgrp, sid, running) = match state(&entry.path()) {
            Ok(state) => state,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        if pgrp != group && !(session && sid == group) {
            continue;
        }
        if running || live_threads(&entry.path()) {
            return true;
        }
    }
    false
}

/// `(pgrp, session, running)` from a /proc stat file.
fn state(path: &std::path::Path) -> std::io::Result<(u32, u32, bool)> {
    let stat = std::fs::read(path.join("stat"))?;
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid process stat");
    // comm can contain non-UTF8, whitespace and parentheses. Only the fields
    // after its final ')' have the kernel's fixed ASCII spelling.
    let close = stat.iter().rposition(|b| *b == b')').ok_or_else(invalid)?;
    let fields = &stat[close + 1..];
    let mut fields = fields
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    let state = fields.next().ok_or_else(invalid)?;
    let _parent = fields.next().ok_or_else(invalid)?;
    let mut number = || {
        fields
            .next()
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(|value| value.parse().ok())
            .ok_or_else(invalid)
    };
    let pgrp = number()?;
    let sid = number()?;
    Ok((pgrp, sid, !matches!(state, b"Z" | b"X")))
}

fn live_threads(path: &std::path::Path) -> bool {
    // A process leader may be a zombie while a worker thread remains inside a
    // blocking, mutating syscall. Do not mistake the leader's state for proof
    // that its entire thread group stopped.
    let threads = match std::fs::read_dir(path.join("task")) {
        Ok(threads) => threads,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    for thread in threads {
        let Ok(thread) = thread else {
            return true;
        };
        match state(&thread.path()) {
            Ok((_, _, true)) => return true,
            Ok((_, _, false)) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    // Orphan zombies cannot execute or mutate files. Only the separate PID1
    // supervisor can reap them; never steal daemon-owned child waits.
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zombie_leader_does_not_hide_live_worker_threads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("task/1")).unwrap();
        std::fs::create_dir_all(dir.path().join("task/2")).unwrap();
        std::fs::write(dir.path().join("stat"), b"1 (name ) \xff) Z 0 42 7").unwrap();
        std::fs::write(dir.path().join("task/1/stat"), "1 (leader) Z 0 42 7").unwrap();
        std::fs::write(dir.path().join("task/2/stat"), "2 (worker) D 0 42 7").unwrap();
        assert_eq!(state(dir.path()).unwrap(), (42, 7, false));
        assert!(live_threads(dir.path()));
        std::fs::write(dir.path().join("task/2/stat"), "2 (worker) Z 0 42 7").unwrap();
        assert!(!live_threads(dir.path()));
        std::fs::write(dir.path().join("task/2/stat"), "malformed").unwrap();
        assert!(live_threads(dir.path()));
    }

    #[tokio::test]
    async fn drain_waits_for_a_killed_group_and_reaps_no_other_children() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let group = ProcessGroup::new(child.id().unwrap());
        let id = group.id;
        assert!(live(id, false));
        group.kill();
        child.wait().await.unwrap();
        group.drain().await;
        assert!(!live(id, false));
    }

    #[tokio::test]
    async fn cancelling_drain_before_completion_still_kills_the_group() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let group = ProcessGroup::new(child.id().unwrap());
        let id = group.id;
        assert!(live(id, false));
        // Cancelling the future before drain completes drops `group`, which
        // kills it. On a fast machine the first kill-and-check round may finish
        // within the timeout instead; either way the group must be gone.
        let _ = tokio::time::timeout(Duration::from_millis(1), group.drain()).await;
        let status = child.wait().await.unwrap();
        assert!(!status.success());
        assert!(!live(id, false));
    }

    // The guest runs on Linux; this reads /proc and needs setsid(1), which macOS lacks.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_session_drains_jobs_in_other_process_groups() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("job");
        // A new session whose shell puts a job into its own process group.
        let mut child = tokio::process::Command::new("setsid")
            .args(["bash", "-c", "set -m; sleep 60 & echo $! > \"$0\"; wait"])
            .arg(&pidfile)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let job: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let leader = child.id().unwrap();
        let (pgrp, sid, _) = state(std::path::Path::new(&format!("/proc/{job}"))).unwrap();
        assert_eq!(sid, leader);
        assert_ne!(
            pgrp, leader,
            "job control did not give the job its own group"
        );
        let group = ProcessGroup::session(leader);
        let started = std::time::Instant::now();
        group.kill();
        child.wait().await.unwrap();
        group.drain().await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "session drain waited for sleep instead of killing the job"
        );
        assert!(!live(leader, true));
        let alive = state(std::path::Path::new(&format!("/proc/{job}")))
            .is_ok_and(|(_, _, running)| running);
        assert!(!alive, "the job survived its session");
    }

    #[tokio::test]
    async fn completed_drain_releases_group_without_post_drain_kill() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let polls = Arc::new(AtomicUsize::new(0));
        let group = ProcessGroup {
            id: 4242,
            session: false,
            hooks: Some(Hooks {
                kill: {
                    let events = events.clone();
                    Arc::new(move |id, session| {
                        assert_eq!((id, session), (4242, false));
                        events.lock().unwrap().push("kill");
                    })
                },
                live: {
                    let events = events.clone();
                    let polls = polls.clone();
                    Arc::new(move |id, session| {
                        assert_eq!((id, session), (4242, false));
                        let alive = polls.fetch_add(1, Ordering::SeqCst) == 0;
                        events.lock().unwrap().push(if alive {
                            "live(true)"
                        } else {
                            "live(false)"
                        });
                        alive
                    })
                },
            }),
        };

        group.drain().await;
        assert_eq!(
            *events.lock().unwrap(),
            ["kill", "live(true)", "kill", "live(false)"]
        );
    }

    #[tokio::test]
    async fn cancelled_drain_issues_kill_on_drop() {
        use std::sync::{Arc, Mutex};

        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let polled = Arc::new(tokio::sync::Notify::new());
        let group = ProcessGroup {
            id: 4243,
            session: true,
            hooks: Some(Hooks {
                kill: {
                    let events = events.clone();
                    Arc::new(move |id, session| {
                        assert_eq!((id, session), (4243, true));
                        events.lock().unwrap().push("kill");
                    })
                },
                live: {
                    let events = events.clone();
                    let polled = polled.clone();
                    Arc::new(move |id, session| {
                        assert_eq!((id, session), (4243, true));
                        events.lock().unwrap().push("live(true)");
                        polled.notify_one();
                        true
                    })
                },
            }),
        };

        {
            let drain = group.drain();
            tokio::pin!(drain);
            tokio::select! {
                _ = &mut drain => panic!("drain should not finish while live returns true"),
                _ = polled.notified() => {}
            }
            assert_eq!(*events.lock().unwrap(), ["kill", "live(true)"]);
        }
        // Leaving the block drops `drain` before completion, running `Drop` and issuing a kill.
        assert_eq!(*events.lock().unwrap(), ["kill", "live(true)", "kill"]);
    }
}
