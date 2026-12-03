//! One owner of terminal input, with an acknowledged pause for cursor queries.
//!
//! Dropping crossterm's `EventStream` wakes its worker but does not join it. A
//! stream wake can also belong to an earlier poll, so it is not proof that the
//! worker released the global input lock. Our reader acknowledges a pause only
//! between polls and never uses crossterm's shutdown waker.
//!
//! On Unix the reader sleeps in `poll(2)` on the terminal and a wake socket
//! rather than in crossterm's timed poll: an idle prompt costs no wakeups at
//! all. Commands and SIGWINCH write to the wake socket; crossterm is only
//! entered with a zero timeout once something is actually ready, so it never
//! holds its input lock while we wait.

use std::time::Duration;

use crossterm::event::Event;
use tokio::sync::{mpsc, oneshot};

/// How long crossterm may wait once readiness says it has something to read.
/// Only paid after input, never while idle.
const DRAIN: Duration = Duration::from_millis(1);

enum Command {
    Pause(oneshot::Sender<()>),
    Resume,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    Ready,
    Hangup,
}

trait ReadyWait: Send + 'static {
    fn wait(&mut self) -> std::io::Result<Wait>;
}

pub(super) struct Keys {
    events: mpsc::UnboundedReceiver<std::io::Result<Event>>,
    commands: std::sync::mpsc::Sender<Command>,
    wake: Wake,
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    before_next: Option<Box<dyn FnMut() + Send>>,
}

impl Keys {
    pub fn new() -> Self {
        let (send, events) = mpsc::unbounded_channel();
        let (commands, receive) = std::sync::mpsc::channel();
        let (wake, ready) = Wake::new();
        let worker = std::thread::spawn(move || {
            run_worker(
                send,
                receive,
                ready,
                crossterm::event::poll,
                crossterm::event::read,
            );
        });
        Self {
            events,
            commands,
            wake,
            worker: Some(worker),
            #[cfg(test)]
            before_next: None,
        }
    }

    /// Keys fed by a test instead of a terminal: no reader thread.
    #[cfg(test)]
    pub fn scripted() -> (Self, mpsc::UnboundedSender<std::io::Result<Event>>) {
        let (send, events) = mpsc::unbounded_channel();
        let (commands, _) = std::sync::mpsc::channel();
        let (wake, _) = Wake::new();
        let keys = Self {
            events,
            commands,
            wake,
            worker: None,
            before_next: None,
        };
        (keys, send)
    }

    /// Check priority before a wait is constructed, independent of which
    /// ready branch `select!` randomly polls first.
    #[cfg(test)]
    pub fn scripted_checked(
        check: impl FnMut() + Send + 'static,
    ) -> (Self, mpsc::UnboundedSender<std::io::Result<Event>>) {
        let (mut keys, send) = Self::scripted();
        keys.before_next = Some(Box::new(check));
        (keys, send)
    }

    pub fn next(&mut self) -> impl Future<Output = Option<std::io::Result<Event>>> + '_ {
        #[cfg(test)]
        if let Some(check) = &mut self.before_next {
            check();
        }
        self.events.recv()
    }

    /// Discard events already queued in the channel before a modal opens or
    /// changes request. Returns `false` if the stream errored or closed.
    pub fn drain(&mut self) -> bool {
        loop {
            match self.events.try_recv() {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(mpsc::error::TryRecvError::Disconnected) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return true,
            }
        }
    }

    pub async fn pause(&mut self) {
        let (ack, paused) = oneshot::channel();
        if self.send(Command::Pause(ack)) {
            // A closed acknowledgement means the reader exited, which is also
            // safe: nobody can be holding its input lock any more.
            let _ = paused.await;
        }
    }

    pub fn resume(&mut self) {
        self.send(Command::Resume);
    }

    fn send(&self, command: Command) -> bool {
        let sent = self.commands.send(command).is_ok();
        self.wake.wake();
        sent
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    send: mpsc::UnboundedSender<std::io::Result<Event>>,
    receive: std::sync::mpsc::Receiver<Command>,
    mut ready: impl ReadyWait,
    mut poll_event: impl FnMut(Duration) -> std::io::Result<bool>,
    mut read_event: impl FnMut() -> std::io::Result<Event>,
) {
    let mut paused = false;
    let mut saw_hangup = false;
    loop {
        let command = if paused {
            receive.recv().ok()
        } else {
            match receive.try_recv() {
                Ok(command) => Some(command),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        };
        match command {
            Some(Command::Pause(ack)) => {
                paused = true;
                let _ = ack.send(());
            }
            Some(Command::Resume) => paused = false,
            Some(Command::Stop) => break,
            None if paused => break,
            None => {}
        }
        if paused {
            continue;
        }
        // Only return once crossterm has nothing buffered: the next wait is on
        // the file descriptor, which cannot see its queue. Not `Duration::ZERO`:
        // crossterm's reader loops `while` time is left, so a zero timeout
        // never reads the terminal (nor drains its parser) and the fd stays
        // ready forever.
        let event = match poll_event(DRAIN) {
            Ok(false) if saw_hangup => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "terminal closed",
            )),
            Ok(false) => match ready.wait() {
                Ok(Wait::Ready) => continue,
                Ok(Wait::Hangup) => {
                    saw_hangup = true;
                    continue;
                }
                Err(error) => Err(error),
            },
            Ok(true) => {
                saw_hangup = false;
                read_event()
            }
            Err(error) => Err(error),
        };
        let failed = event.is_err();
        if send.send(event).is_err() || failed {
            break;
        }
    }
}

#[cfg(unix)]
use unix::Wake;

#[cfg(unix)]
mod unix {
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    /// The sending half: commands and SIGWINCH both land here.
    pub(super) struct Wake {
        writer: UnixStream,
        signal: Option<signal_hook::SigId>,
    }

    /// The reader's half: the terminal and the wake socket, waited on together.
    pub(super) struct Ready {
        tty: Option<OwnedFd>,
        reader: UnixStream,
    }

    impl Wake {
        pub fn new() -> (Self, Ready) {
            let (reader, writer) = UnixStream::pair().expect("socketpair for the key reader");
            let _ = reader.set_nonblocking(true);
            let _ = writer.set_nonblocking(true);
            // crossterm learns of a resize from its own SIGWINCH pipe, which
            // this poll does not watch. Wake it so it can report the Resize.
            let signal = writer.try_clone().ok().and_then(|pipe| {
                signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, pipe).ok()
            });
            // With `use-dev-tty` crossterm reads the controlling terminal, not
            // stdin. A second descriptor on the same device sees the same
            // readiness.
            let tty = std::fs::File::open("/dev/tty")
                .map(OwnedFd::from)
                .or_else(|_| std::io::stdin().as_fd().try_clone_to_owned())
                .ok();
            (Self { writer, signal }, Ready { tty, reader })
        }

        pub fn wake(&self) {
            // A full socket already holds a wake; that is all a wake is.
            let _ = (&self.writer).write(b"w");
        }
    }

    impl Drop for Wake {
        fn drop(&mut self) {
            if let Some(signal) = self.signal.take() {
                signal_hook::low_level::unregister(signal);
            }
        }
    }

    impl super::ReadyWait for Ready {
        /// Block until the terminal is readable or someone woke us.
        fn wait(&mut self) -> std::io::Result<super::Wait> {
            let mut fds = [
                libc::pollfd {
                    fd: self.reader.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.tty.as_ref().map_or(-1, |fd| fd.as_raw_fd()),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two valid pollfd entries; a negative fd is ignored.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if n < 0 {
                let error = std::io::Error::last_os_error();
                return match error.kind() {
                    std::io::ErrorKind::Interrupted => Ok(super::Wait::Ready),
                    _ => Err(error),
                };
            }
            if fds[0].revents != 0 {
                let mut sink = [0u8; 64];
                while matches!(self.reader.read(&mut sink), Ok(n) if n > 0) {}
            }
            let tty = fds[1].revents;
            if tty & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                if tty & libc::POLLIN == 0 {
                    // Nothing left to read and nothing will come: without this
                    // a hung-up terminal would spin the reader.
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "terminal closed",
                    ));
                }
                // Hung-up ttys can report POLLIN alongside POLLHUP|POLLERR and
                // then yield 0-byte reads; allow one poll attempt for buffered
                // events before treating it as terminal loss.
                return Ok(super::Wait::Hangup);
            }
            Ok(super::Wait::Ready)
        }
    }

    #[cfg(test)]
    pub(super) fn ready_with_tty(tty: OwnedFd) -> (Wake, Ready) {
        let (mut wake, mut ready) = Wake::new();
        wake.signal = None;
        ready.tty = Some(tty);
        (wake, ready)
    }
}

#[cfg(not(unix))]
use portable::Wake;

#[cfg(not(unix))]
mod portable {
    use std::time::Duration;

    /// No descriptor to wait on: fall back to crossterm's timed poll.
    pub(super) struct Wake;
    pub(super) struct Ready;

    impl Wake {
        pub fn new() -> (Self, Ready) {
            (Self, Ready)
        }

        pub fn wake(&self) {}
    }

    impl super::ReadyWait for Ready {
        fn wait(&mut self) -> std::io::Result<super::Wait> {
            crossterm::event::poll(Duration::from_millis(10)).map(|_| super::Wait::Ready)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::collections::VecDeque;

    struct FakeReady(VecDeque<std::io::Result<Wait>>);

    impl ReadyWait for FakeReady {
        fn wait(&mut self) -> std::io::Result<Wait> {
            self.0.pop_front().unwrap_or_else(|| {
                panic!("worker kept spinning after hangup instead of reporting terminal loss")
            })
        }
    }

    #[test]
    fn worker_reports_broken_pipe_after_hangup_with_no_buffered_events() {
        let (send, mut events) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let ready = FakeReady(VecDeque::from([Ok(Wait::Hangup)]));

        run_worker(
            send,
            cmd_rx,
            ready,
            |_| Ok(false),
            || unreachable!("no event should be read"),
        );

        let err = events
            .try_recv()
            .expect("worker must emit terminal loss")
            .expect_err("expected BrokenPipe error");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn worker_drains_final_buffered_event_before_reporting_hangup() {
        let (send, mut events) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let ready = FakeReady(VecDeque::from([Ok(Wait::Hangup), Ok(Wait::Hangup)]));
        let mut polls = VecDeque::from([false, true, false]);

        run_worker(
            send,
            cmd_rx,
            ready,
            |_| Ok(polls.pop_front().unwrap_or(false)),
            || {
                Ok(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE,
                )))
            },
        );

        let ev = events.try_recv().unwrap().unwrap();
        assert_eq!(
            ev,
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))
        );
        let err = events.try_recv().unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[test]
    fn unix_wait_surfaces_hangup_even_when_pollin_is_set() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let (a, b) = UnixStream::pair().unwrap();
        drop(b);
        let fd: OwnedFd = a.into();
        let (_wake, mut ready) = unix::ready_with_tty(fd);
        match ready.wait() {
            Ok(Wait::Hangup) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            other => panic!("expected Hangup or BrokenPipe on closed peer, got {other:?}"),
        }
    }
}
