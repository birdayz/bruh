//! The sandbox host needs Linux (gVisor, Firecracker, KVM): elsewhere the
//! binary only says so (`docs/specs/platforms.md`).

#[cfg(target_os = "linux")]
#[path = "main/linux.rs"]
mod platform;

#[cfg(not(target_os = "linux"))]
#[path = "main/unsupported.rs"]
mod platform;

fn main() -> anyhow::Result<()> {
    platform::main()
}
