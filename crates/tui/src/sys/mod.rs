//! Platform code of the terminal frontend: waiting for the terminal to become
//! readable. Linux polls; macOS's `poll(2)` does not support devices and reports
//! `/dev/tty` invalid, so it selects instead.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;

/// What a wait saw on the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tty {
    /// Nothing to read yet.
    Quiet,
    /// Input is waiting.
    Readable,
    /// The terminal hung up, but may still hold the last bytes it was sent.
    HungUp,
    /// The terminal hung up and nothing is left to read.
    Closed,
}

/// What woke a wait: the wake descriptor, the terminal, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Woke {
    pub wake: bool,
    pub tty: Tty,
}
