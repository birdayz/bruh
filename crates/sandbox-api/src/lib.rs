//! The sandbox host and guest API ([RFC 0026](../../../docs/rfcs/0026-sandbox-api.md)).
//!
//! The contract is `proto/bruh/sandbox/v1`: `GuestService`, served by
//! `bruh-sandbox-guestd` inside each sandbox and proxied by the host, and the
//! host's `HostService`, `SandboxService`, `SnapshotService` and
//! `OperationService`, served by `bruh-sandbox-hostd`. Every service speaks the
//! Connect protocol, gRPC and gRPC-Web. [`client::Channel`] opens the sockets.
//!
//! Lifecycle commands accept durable desired `Sandbox.spec.execution`; transport
//! success is not convergence. Inspect `Operation.outcome`, then the current
//! generation/incarnation-bound status. [`lifecycle::readiness`] deliberately
//! treats absent or stale status as Unknown, even when legacy state says Running.
//! See the [controller contract](../../../docs/specs/sandbox-controller.md).

/// Messages, generated from `proto/bruh/sandbox/v1` by `just sandbox-proto`.
#[rustfmt::skip]
#[allow(clippy::all)]
#[path = "gen/buffa/mod.rs"]
pub mod proto;
/// Service traits, servers and clients, generated with the messages.
#[rustfmt::skip]
#[allow(clippy::all)]
#[path = "gen/connect/mod.rs"]
pub mod connect;

pub mod client;
pub mod forward;
pub mod lifecycle;
pub mod mount;
pub mod vm;

pub use connect::bruh::sandbox::v1 as service;
pub use proto::bruh::sandbox::v1 as pb;

/// On a host's `GuestService`, routes a call to this sandbox's guest. Its
/// value is a sandbox ID or name.
pub const SANDBOX_HEADER: &str = "bruh-sandbox-id";

/// The host daemon's default Unix socket.
pub const HOST_SOCKET: &str = "/run/bruh-sandbox/hostd.sock";

/// The guest daemon's `GuestService` socket inside a sandbox.
pub const GUEST_SOCKET: &str = "/run/bruh/guest.sock";

/// The HTTP/2 `:authority` used on local sockets and byte-stream bridges.
pub const AUTHORITY: &str = "http://localhost";
