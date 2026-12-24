//! `bruh-sandbox-hostd`: a root sandbox host serving the RFC 0026 host API
//! (`proto/bruh/sandbox/v1/host.proto`) and a `GuestService` proxy on a local
//! Unix socket. Sandboxes run under gVisor's `runsc` or in Firecracker
//! microVMs; storage, lifecycle, durability and the security profiles are
//! described in this crate's README.
//!
//! Linux-only (`docs/specs/platforms.md`): elsewhere the library is empty.
#![cfg(target_os = "linux")]
pub mod backend;
pub mod catalog;
pub mod controller;
pub mod error;
pub mod firecracker;
pub mod guest;
pub mod host;
pub mod images;
pub mod network;
pub mod records;
pub mod resources;
pub mod runtime;
pub mod service;
pub mod storage;
pub mod top;
