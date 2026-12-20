//! The sandbox guest daemon: `GuestService` on a private Unix socket and,
//! for Substrate, over an authenticated WebSocket. No controller credentials
//! or model code.
pub mod guest;
pub mod network;
mod process_group;
#[cfg(target_os = "linux")]
pub mod vsock;
