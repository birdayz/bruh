//! `bruh.web.v1.BruhService`, the protocol of every interactive frontend
//! (RFC 0037): the browser's, the terminal's, a daemon's attached terminal's.
//!
//! The host (`bruh-web`) serves it and converts core's values into it; the
//! terminal (`bruh-tui`) is its client and renders its messages. Neither
//! needs the other: what crosses between them is defined here.

/// Messages, generated from `proto/bruh/web/v1` by `just web-proto`.
#[rustfmt::skip]
#[allow(clippy::all)]
#[path = "gen/buffa/mod.rs"]
pub mod proto;
/// The service's traits, server and client, generated with the messages.
#[rustfmt::skip]
#[allow(clippy::all)]
#[path = "gen/connect/mod.rs"]
pub mod connect;

pub mod client;

pub use connect::bruh::web::v1 as service;
pub use proto::bruh::web::v1 as pb;
