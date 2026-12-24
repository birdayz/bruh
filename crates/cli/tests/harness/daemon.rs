//! A `bruh daemon` owning conversations, and `bruh --attach` terminals on it.
//!
//! The same scratch directory, configuration and scripted model as `Session`,
//! so a test can run one conversation both ways and compare what it shows.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::{Pty, Session};

/// A daemon on a socket in this test's scratch directory, stopped on drop.
pub struct Daemon {
    child: Child,
    pub socket: PathBuf,
    pub dir: PathBuf,
    cols: u16,
    rows: u16,
}

/// What the daemon's directory holds before it starts.
pub struct Setup<'a> {
    pub script: &'a str,
    /// Merged as `Session` merges it (`test_config`): `scrollback-items: 0` and
    /// `tools.mode: standard` unless set.
    pub config: Option<&'a str>,
    /// The project's `AGENTS.md`.
    pub context: Option<&'a str>,
    pub cols: u16,
    pub rows: u16,
}

impl<'a> Setup<'a> {
    pub fn new(script: &'a str) -> Self {
        Setup {
            script,
            config: None,
            context: None,
            cols: 80,
            rows: 24,
        }
    }
}

impl Daemon {
    pub fn start(script: &str) -> Self {
        Self::start_with(Setup::new(script))
    }

    pub fn start_with(setup: Setup<'_>) -> Self {
        let dir = Session::directory();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".bruh")).unwrap();
        let config = super::test_config(setup.config.unwrap_or_default());
        std::fs::write(dir.join(".bruh/config.yaml"), config).unwrap();
        if let Some(context) = setup.context {
            std::fs::write(dir.join("AGENTS.md"), context).unwrap();
        }
        std::fs::write(dir.join("script.json"), setup.script).unwrap();
        let socket = dir.join("d.sock");
        let child = Self::spawn(&dir, &socket);
        Daemon {
            child,
            socket,
            dir,
            cols: setup.cols,
            rows: setup.rows,
        }
    }

    fn spawn(dir: &std::path::Path, socket: &std::path::Path) -> Child {
        let child = Command::new(env!("CARGO_BIN_EXE_bruh"))
            .args(["daemon", "--provider", "mock/default", "--socket"])
            .arg(socket)
            .env(bruh_core::mock::SCRIPT_ENV, dir.join("script.json"))
            .env("HOME", dir)
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("BRUH_WEB_TOKEN")
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the daemon");
        let started = Instant::now();
        while !socket.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the daemon did not listen"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        child
    }

    /// Stop the daemon as a restart does, gracefully; its conversations
    /// close and its socket goes.
    pub fn stop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let started = Instant::now();
        while self.child.try_wait().ok().flatten().is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the daemon did not stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The daemon's process id, for diagnostics.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Freeze the daemon (`SIGSTOP`) or let it go on (`SIGCONT`): a daemon
    /// that is there but slow to answer, as on a loaded machine.
    pub fn pause(&self, paused: bool) {
        let signal = if paused { libc::SIGSTOP } else { libc::SIGCONT };
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    /// Start it again on the same socket and directory, answering `script`.
    pub fn start_again(&mut self, script: &str) {
        std::fs::write(self.dir.join("script.json"), script).unwrap();
        self.child = Self::spawn(&self.dir, &self.socket);
    }

    /// `bruh --attach` on a pty, with its prompt up.
    pub fn attach(&self, extra: &[&str]) -> Pty {
        let mut pty = self.terminal(extra);
        pty.until_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
        pty
    }

    pub fn auto_terminal(&self, extra: &[&str]) -> Pty {
        self.terminal_with_attach(extra, false)
    }

    /// A new terminal, including attachments made while the root is running.
    pub fn terminal(&self, extra: &[&str]) -> Pty {
        self.terminal_with_attach(extra, true)
    }

    fn terminal_with_attach(&self, extra: &[&str], attach: bool) -> Pty {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bruh"));
        if attach {
            cmd.arg("--attach");
        }
        cmd.arg("--socket").arg(&self.socket);
        cmd.args(extra);
        cmd.env("HOME", &self.dir);
        cmd.env_remove("XDG_RUNTIME_DIR");
        cmd.current_dir(&self.dir);
        cmd.env("LANG", "C.UTF-8");
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("NO_COLOR");
        Pty::spawn_draining(cmd, self.cols, self.rows).expect("pty")
    }

    /// The journals the daemon wrote.
    pub fn journals(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(self.dir.join(".bruh/sessions"))
            .map(|entries| {
                entries
                    .filter_map(|entry| Some(entry.ok()?.path()))
                    .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
