//! A pseudo-terminal, so the thing under test is the thing that ships.
//!
//! The frontend could have been tested in-process by swapping the backend for a
//! fake. That would test a different program: an inline viewport is placed from
//! a cursor-position *reply*, raw mode changes what a keystroke even looks like,
//! and both of the last two rendering bugs lived in exactly that seam. A fake
//! backend answers every query perfectly and so proves nothing about the one
//! thing that was broken.
//!
//! So: a real pty, the real binary, and a terminal on the other end that
//! answers. What the test asserts on is the grid in `Vt`, which is what a person
//! would have been looking at.

use std::io;
use std::os::unix::io::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::vt::Vt;

mod sys;

pub struct Pty {
    master: RawFd,
    /// With `spawn_draining`: what the program wrote, read off the master as
    /// it comes, as a terminal always consumes its output.
    output: Option<mpsc::Receiver<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    stop_reading: Arc<AtomicBool>,
    child: Child,
    pub vt: Vt,
    /// Everything the program has written, kept for failure messages. A screen
    /// that is wrong is much easier to explain with the byte stream beside it.
    pub raw: Vec<u8>,
    hold_replies: bool,
    held_output: Option<Vec<u8>>,
    /// Stopped with `stop`: no frame in progress will be finished.
    stopped: bool,
}

impl Pty {
    /// Spawn `cmd` attached to a fresh pty of the given size.
    pub fn spawn(mut cmd: Command, cols: u16, rows: u16) -> io::Result<Self> {
        let master = open_master()?;
        let slave_path = slave_name(master)?;

        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&slave_path)?
            .into_raw_fd();
        // After the slave is open: macOS refuses terminal ioctls on a master
        // whose slave has never been opened (ENOTTY).
        set_size(master, cols, rows)?;

        // Three separate descriptors: `Stdio::from_raw_fd` takes ownership, and
        // handing the same fd over three times is a triple close.
        let (out, err) = (dup(slave)?, dup(slave)?);
        cmd.stdin(unsafe { Stdio::from_raw_fd(slave) })
            .stdout(unsafe { Stdio::from_raw_fd(out) })
            .stderr(unsafe { Stdio::from_raw_fd(err) });

        unsafe {
            cmd.pre_exec(move || {
                // Its own session, with this pty as the controlling terminal.
                // Without it `/dev/tty` in the child resolves to whatever
                // terminal ran the test suite, and crossterm writes its
                // capability queries *there* — where nobody answers them.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        // The parent's copies of the slave are owned by `cmd` and close when it
        // is dropped at the end of this function — which is also what makes the
        // master report end-of-file when the child exits. Closing them by hand
        // here is a double close, and the runtime aborts the process for it.
        drop(cmd);

        Ok(Pty {
            master,
            output: None,
            reader: None,
            stop_reading: Arc::new(AtomicBool::new(false)),
            child,
            vt: Vt::new(cols as usize, rows as usize),
            raw: Vec::new(),
            hold_replies: false,
            held_output: None,
            stopped: false,
        })
    }

    /// `spawn`, with the program's output read off the master as it comes
    /// rather than only while the test pumps.
    ///
    /// For a test that drives several terminals: waiting on one while
    /// another's output piles up blocks that program in its writes once the pty
    /// buffer is full, which on macOS takes a few kilobytes, and a blocked
    /// attached terminal stops reading its daemon too. A single terminal keeps
    /// the plain `spawn`: some tests rely on that backpressure to catch the
    /// program mid-render.
    pub fn spawn_draining(cmd: Command, cols: u16, rows: u16) -> io::Result<Self> {
        let mut pty = Self::spawn(cmd, cols, rows)?;
        let (sender, output) = mpsc::channel();
        // Close-on-exec for the same reason as the master itself.
        let fd = unsafe { libc::fcntl(pty.master, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let stop = pty.stop_reading.clone();
        pty.reader = Some(std::thread::spawn(move || read_output(fd, &sender, &stop)));
        pty.output = Some(output);
        Ok(pty)
    }

    /// The program's pid, for signalling it as something outside would.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Close the terminal under the program, as closing its window does: the
    /// kernel hangs up the session. Returns how the program ended.
    pub fn hang_up(&mut self) -> std::process::ExitStatus {
        self.close_master();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status;
            }
            assert!(std::time::Instant::now() < deadline, "no exit after hangup");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Send bytes as if typed.
    pub fn send(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while at < bytes.len() {
            let n =
                unsafe { libc::write(self.master, bytes[at..].as_ptr().cast(), bytes.len() - at) };
            if n <= 0 {
                return;
            }
            at += n as usize;
        }
    }

    /// Resize the terminal under the program, as dragging a window does.
    ///
    /// The kernel raises SIGWINCH in the child, which is how a real one finds
    /// out. The emulator is resized to match, since it is the terminal here.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let _ = set_size(self.master, cols, rows);
        self.vt.resize(cols as usize, rows as usize);
    }

    /// `resize`, then wait for the program to have written something for the
    /// new size.
    ///
    /// The emulator reflows at once, but the program repaints when it handles
    /// its SIGWINCH. Settling on silence alone can judge the reflowed screen
    /// before the program has written anything at all, and that is a screen no
    /// one ever saw: on a loaded machine the program is easily quiet for longer
    /// than any settling window. A resize to the current size raises no signal
    /// and so waits for nothing.
    pub fn resize_repainted(&mut self, cols: u16, rows: u16) {
        let changed = self.vt.size() != (cols as usize, rows as usize);
        let written = self.raw.len();
        self.resize(cols, rows);
        if changed {
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.raw.len() == written && Instant::now() < deadline {
                self.pump(Duration::from_millis(20));
            }
        }
    }

    /// Grow a terminal which adds the new rows below its existing grid.
    pub fn grow_below(&mut self, rows: u16) {
        self.vt.grow_below(rows as usize);
        let (cols, _) = self.vt.size();
        let _ = set_size(self.master, cols as u16, rows);
    }

    /// Shrink a terminal which discards unused rows below its existing grid.
    pub fn shrink_below(&mut self, rows: u16) {
        self.vt.shrink_below(rows as usize);
        let (cols, _) = self.vt.size();
        let _ = set_size(self.master, cols as u16, rows);
    }

    /// Resize while modelling a terminal which reflows soft-wrapped rows.
    /// DECAWM-off rows are physical, so the terminal must leave their tail put.
    pub fn resize_reflowing_tail(&mut self, cols: u16, rows: u16, tail: usize, up: usize) {
        self.vt.resize(cols as usize, rows as usize);
        if self.vt.auto_wrap {
            self.vt.displace_tail_up(tail, up);
        }
        let _ = set_size(self.master, cols, rows);
    }

    /// Force a physical tail displacement to exercise the cursor-anchored
    /// fallback independently of the normal no-autowrap contract.
    pub fn resize_displacing_tail(&mut self, cols: u16, rows: u16, tail: usize, up: usize) {
        self.vt.resize(cols as usize, rows as usize);
        self.vt.displace_tail_up(tail, up);
        let _ = set_size(self.master, cols, rows);
    }

    pub fn type_text(&mut self, text: &str) {
        self.send(text.as_bytes());
    }

    /// Read whatever is waiting, feed it to the terminal, and answer anything
    /// the program asked. Returns whether any bytes arrived.
    ///
    /// The reply half is not optional: an inline viewport is built from a
    /// cursor-position report, so a harness that only reads is a harness the
    /// frontend refuses to start under.
    pub fn pump(&mut self, wait: Duration) -> bool {
        let mut any = false;
        let mut next = self.next_output(wait);
        while let Some(got) = next.take() {
            self.raw.extend_from_slice(&got);
            if let Some(held) = &mut self.held_output {
                held.extend_from_slice(&got);
            } else {
                self.vt.feed(&got);
            }
            any = true;
            // A draining terminal takes everything queued; reading the master
            // directly stays one read per pump, a pace the mid-stream resize
            // tests rely on.
            if self.output.is_some() {
                next = self.next_output(Duration::ZERO);
            }
        }
        if !self.hold_replies && !self.vt.replies.is_empty() {
            let reply = std::mem::take(&mut self.vt.replies);
            self.send(&reply);
        }
        any
    }

    /// Foot pauses PTY consumption during a drag: bytes written against the
    /// old ioctl size can be applied only after its grid reflows. Keep draining
    /// the kernel so tests don't depend on its finite PTY buffer capacity.
    pub fn hold_output(&mut self, hold: bool) {
        if hold {
            assert!(self.held_output.is_none());
            self.held_output = Some(Vec::new());
        } else if let Some(bytes) = self.held_output.take() {
            self.vt.feed(&bytes);
        }
    }

    /// Delay terminal replies, so a test can resize while the frontend waits
    /// inside a cursor query rather than hoping to hit that race with sleeps.
    pub fn hold_replies(&mut self, hold: bool) {
        self.hold_replies = hold;
    }

    pub fn until_asked(&mut self) {
        assert!(
            self.hold_replies,
            "queries must be held to observe the wait"
        );
        // The program waits for the reply inside its frame.
        self.until_mid_frame(|vt| !vt.replies.is_empty());
    }

    /// Stop the child between paints to deliver a burst of terminal changes
    /// deterministically. SIGWINCH may coalesce, but the screen still changed.
    pub fn stop(&mut self) {
        unsafe {
            assert_eq!(libc::kill(self.child.id() as i32, libc::SIGSTOP), 0);
            let mut status = 0;
            assert_eq!(
                libc::waitpid(self.child.id() as i32, &mut status, libc::WUNTRACED),
                self.child.id() as i32
            );
            assert!(libc::WIFSTOPPED(status));
        }
        self.stopped = true;
    }

    pub fn resume(&mut self) {
        unsafe {
            assert_eq!(libc::kill(self.child.id() as i32, libc::SIGCONT), 0);
        }
        self.stopped = false;
    }

    /// An uncatchable exit: unlike Ctrl-D, no terminal-mode guards can run.
    ///
    /// Reaped while the output is drained: macOS's exit waits for the
    /// terminal's output queue to empty, so a parent that only waits never
    /// sees it finish.
    pub fn kill(&mut self) -> std::process::ExitStatus {
        self.child.kill().expect("kill child");
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("reap child") {
                break status;
            }
            self.pump(Duration::from_millis(20));
        };
        self.settle();
        status
    }

    /// Wait for ordinary frontend shutdown while servicing terminal replies.
    pub fn wait_for_exit(&mut self, limit: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for frontend exit") {
                self.settle();
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "frontend did not exit\n{}",
                self.vt.screen()
            );
            self.pump(Duration::from_millis(20));
        }
    }

    /// CPU time the program has used so far, across all of its threads.
    pub fn cpu_time(&self) -> Duration {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))
            .expect("the program is running");
        // The command name may contain spaces; the fields after it do not.
        let fields: Vec<&str> = stat[stat.rfind(')').expect("stat has a comm") + 2..]
            .split(' ')
            .collect();
        // utime and stime, the 14th and 15th fields counting from pid.
        let ticks: u64 = fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        Duration::from_millis(ticks * 1000 / per_second)
    }

    /// How many times each of the program's threads has gone to sleep and been
    /// woken, by thread. A thread that exits drops out of the next reading.
    pub fn wakeups(&self) -> std::collections::HashMap<String, (String, u64)> {
        let tasks = format!("/proc/{}/task", self.child.id());
        std::fs::read_dir(tasks)
            .expect("the program is running")
            .filter_map(|task| {
                let task = task.ok()?.path();
                let status = std::fs::read_to_string(task.join("status")).ok()?;
                let field = |name: &str| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(|value| value.trim().to_string())
                };
                let name = field("Name:")?;
                let switches = field("voluntary_ctxt_switches:")?.parse().ok()?;
                let tid = task.file_name()?.to_string_lossy().into_owned();
                Some((tid, (name, switches)))
            })
            .collect()
    }

    /// Everything the program has written, as text.
    ///
    /// For asserting on something longer than the terminal is wide. A line that
    /// wraps is two rows on the screen and one write here, and which of those a
    /// test should care about depends on what it is checking: layout wants the
    /// rows, a command someone will paste wants the line.
    pub fn written(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    /// Pump until `f` holds, or give up.
    ///
    /// This is what keeps these tests off `sleep`. A test says what it is
    /// waiting for — a line on screen, a region of a given height — and waits
    /// for exactly that, so it is neither slow when things are fast nor flaky
    /// when they are slow.
    pub fn until(&mut self, f: impl Fn(&Vt) -> bool) -> &mut Self {
        self.until_within(Duration::from_secs(30), f)
    }

    /// Wait for a shape in a deliberately animated live region. Unlike
    /// `until`, this does not wait for terminal silence after the predicate:
    /// a running-tool spinner has no silent frame until the tool finishes.
    ///
    /// It matches only between frames, never inside a synchronized update:
    /// a terminal shows whole frames, and a pty can hand one over in pieces
    /// (macOS's in about 1 KiB). `until_mid_frame` is for a test that means
    /// to catch a frame half written. A stopped program is matched as it is.
    pub fn until_volatile(&mut self, f: impl Fn(&Vt) -> bool) -> &mut Self {
        self.until_volatile_within(Duration::from_secs(30), f)
    }

    pub fn until_volatile_within(&mut self, limit: Duration, f: impl Fn(&Vt) -> bool) -> &mut Self {
        let whole = |pty: &Pty, vt: &Vt| pty.stopped || vt.sync_depth == 0;
        self.until_any_within(limit, |pty, vt| whole(pty, vt) && f(vt))
    }

    /// `until_volatile`, also matching inside a frame still being written.
    pub fn until_mid_frame(&mut self, f: impl Fn(&Vt) -> bool) -> &mut Self {
        self.until_mid_frame_within(Duration::from_secs(30), f)
    }

    pub fn until_mid_frame_within(
        &mut self,
        limit: Duration,
        f: impl Fn(&Vt) -> bool,
    ) -> &mut Self {
        self.until_any_within(limit, |_, vt| f(vt))
    }

    fn until_any_within(&mut self, limit: Duration, f: impl Fn(&Pty, &Vt) -> bool) -> &mut Self {
        let deadline = Instant::now() + limit;
        loop {
            if f(self, &self.vt) {
                return self;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for volatile screen shape\n--- screen {:?} ---\n{}\n\
                     --- cursor ---\n({}, {})\n--- bytes written ---\n{}",
                    self.vt.size(),
                    self.vt.screen(),
                    self.vt.cx,
                    self.vt.cy,
                    self.written().escape_debug()
                );
            }
            self.pump(Duration::from_millis(20));
        }
    }

    pub fn until_within(&mut self, limit: Duration, f: impl Fn(&Vt) -> bool) -> &mut Self {
        let deadline = Instant::now() + limit;
        loop {
            if f(&self.vt) {
                // Let anything already in flight land, so an assertion made
                // right after this sees a settled screen rather than the first
                // frame that happened to satisfy the predicate.
                self.settle();
                if f(&self.vt) {
                    return self;
                }
            }
            if Instant::now() >= deadline {
                let alive = matches!(self.child.try_wait(), Ok(None));
                panic!(
                    "timed out waiting for the screen to settle into shape\n\
                     --- screen ---\n{}\n--- cursor ---\n({}, {})\n\
                     --- child still running: {} ---\n\
                     --- bytes written ({}) ---\n{}",
                    self.vt.screen(),
                    self.vt.cx,
                    self.vt.cy,
                    alive,
                    self.raw.len(),
                    String::from_utf8_lossy(&self.raw).escape_debug(),
                );
            }
            self.pump(Duration::from_millis(20));
        }
    }

    /// Keep servicing the PTY for `duration`, including terminal query
    /// replies, then on to the end of a frame in progress (`finish_frame`).
    /// Useful when the state under test is intentionally invisible.
    pub fn pump_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump(Duration::from_millis(20));
        }
        self.finish_frame();
    }

    /// Pump to the end of a synchronized update in progress, so what is read
    /// next is a screen a terminal would show rather than one half repainted.
    /// Not while the program is stopped (`stop`): it would never finish it.
    pub fn finish_frame(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.stopped && self.vt.sync_depth != 0 && Instant::now() < deadline {
            self.pump(Duration::from_millis(5));
        }
    }

    /// Pump until the program has been quiet for a moment.
    ///
    /// Quiet, not "finished": a frontend with a frame budget writes nothing
    /// between frames, so silence is the only signal that the last frame was
    /// the last one. The window is longer than that budget on purpose.
    pub fn settle(&mut self) {
        let quiet = Duration::from_millis(120);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let last = Instant::now();
            if !self.pump(quiet) {
                return;
            }
            if last > deadline {
                // Never quiet (a spinner, say): at least do not stop inside a
                // frame, which shows rows a terminal has not displayed yet.
                self.finish_frame();
                return;
            }
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if std::thread::panicking() {
            super::keep_scratch();
        }
        let _ = self.child.kill();
        // Hang up before reaping: macOS's exit waits for the terminal's
        // output queue to drain, which nobody reads any more.
        self.close_master();
        let _ = self.child.wait();
    }
}

impl Pty {
    /// The next bytes the program wrote, waiting at most `wait`.
    fn next_output(&mut self, wait: Duration) -> Option<Vec<u8>> {
        let Some(output) = &self.output else {
            if !poll_in(self.master, wait) {
                return None;
            }
            let mut buf = vec![0u8; read_size()];
            let n = unsafe { libc::read(self.master, buf.as_mut_ptr().cast(), buf.len()) };
            return (n > 0).then(|| buf[..n as usize].to_vec());
        };
        match output.recv_timeout(wait) {
            Ok(chunk) => Some(chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The program has gone; still take the time a wait would.
                std::thread::sleep(wait);
                None
            }
        }
    }

    /// Stop reading and close the master, which hangs the terminal up.
    fn close_master(&mut self) {
        self.stop_reading.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if self.master >= 0 {
            close(self.master);
            self.master = -1;
        }
    }
}

/// How much one read of the program's output takes: 8 KiB, or
/// `BRUH_TEST_PTY_CHUNK` bytes, to hand frames over in pieces as macOS's
/// small pty buffer does.
fn read_size() -> usize {
    std::env::var("BRUH_TEST_PTY_CHUNK")
        .ok()
        .and_then(|size| size.parse().ok())
        .filter(|size| *size > 0)
        .unwrap_or(8192)
}

/// Read the master's copy `fd` until the program's side closes or `stop`.
fn read_output(fd: RawFd, sender: &mpsc::Sender<Vec<u8>>, stop: &AtomicBool) {
    let mut buf = vec![0u8; read_size()];
    while !stop.load(Ordering::Relaxed) {
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // A hang-up counts too: the read then ends the loop with EIO or 0.
        // Waiting for POLLIN alone would spin on a closed slave's POLLHUP.
        if unsafe { libc::poll(&mut p, 1, 20) } <= 0 || p.revents == 0 {
            continue;
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 || sender.send(buf[..n as usize].to_vec()).is_err() {
            break;
        }
    }
    close(fd);
}

fn open_master() -> io::Result<RawFd> {
    let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::grantpt(fd) } < 0 || unsafe { libc::unlockpt(fd) } < 0 {
        let e = io::Error::last_os_error();
        close(fd);
        return Err(e);
    }
    // Close-on-exec, or every child — the program under test included —
    // inherits the master, and closing the test's copy never hangs the
    // terminal up.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(fd)
}

fn slave_name(master: RawFd) -> io::Result<String> {
    let mut buf = [0 as libc::c_char; 128];
    sys::slave_name(master, &mut buf)?;
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn set_size(fd: RawFd, cols: u16, rows: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn dup(fd: RawFd) -> io::Result<RawFd> {
    let out = unsafe { libc::dup(fd) };
    if out < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(out)
}

fn close(fd: RawFd) {
    unsafe { libc::close(fd) };
}

/// Whether `fd` has something to read within `wait`.
fn poll_in(fd: RawFd, wait: Duration) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = wait.as_millis().min(i32::MAX as u128) as i32;
    let n = unsafe { libc::poll(&mut p, 1, ms) };
    n > 0 && p.revents & libc::POLLIN != 0
}
