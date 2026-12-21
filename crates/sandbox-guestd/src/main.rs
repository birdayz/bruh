//! The guest daemon runs inside a Linux sandbox (a microVM or container), so
//! the binary is Linux-only; the library's GuestService also builds elsewhere
//! for the controller's tests.
#[cfg(target_os = "linux")]
include!("guestd.rs");

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bruh-sandbox-guestd runs inside a Linux sandbox guest");
    std::process::exit(1);
}
