//! What the `os` and `process_methods` bindings ask the system that Linux
//! and macOS answer differently, each ported from libuv's file for it
//! (linux.c; darwin.c and bsd-ifaddrs.c).
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
