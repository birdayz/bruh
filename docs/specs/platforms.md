# Platforms

bruh runs on Linux and macOS. Windows may follow, not soon. Until then there is
no Windows or `cfg(not(unix))` fallback code, and the binary crate refuses other
targets with one `compile_error!`.

Everything operating-system specific is kept apart from portable code, so that a
port adds files instead of editing logic: `std::os::unix`, `libc`, signals,
process groups, file modes, sockets, `/proc` and similar live in the platform
modules below (`sys/unix.rs` for what Linux and macOS share), and portable code
calls them through an interface that does not mention Unix. Adding Windows then
means a `sys/windows.rs` per module and removing the `compile_error!`.

## Features by platform

| Feature | Linux | macOS |
|---|---|---|
| Agent, providers, terminal UI, web UI, script, MCP, skills, secrets | yes | yes |
| Browser (Firefox), phone (adb), Docker and SSH computers | yes | yes |
| Dictation in the browser UI | yes | yes |
| Dictation in the terminal (PipeWire's `pw-record`) | yes | no |
| Desktop control (sway, X11) | yes | no |
| `bruh service` (systemd units) | yes | no |
| `claude-code-sdk` provider | yes | no; setup and use say so ([why](../../crates/claude-code-sdk/README.md#ownership-and-isolation)) |
| Workspace mounts of computers (SSHFS/FUSE) | yes | no |
| Noticing that a finished command left something running that holds its output | yes | no; the call returns as on Linux, without the note |
| VM sandbox host and guest daemon (Firecracker, KVM, vsock) | yes | no; the `bruh sandbox` client works |
| [Durable supervision of local Bash jobs nested in `script`](core-tools.md#bash) | yes, with a session journal | no; temporary spools only |
| `fs.watch` in `script` (inotify) | yes | no; it fails with ENOSYS |
| Telling a busy session-messaging owner or daemon (full socket backlog) from a stale socket | yes | no: macOS refuses both alike, so a busy one can be taken for stale ([#67](https://github.com/birdayz/bruh/issues/67)) |

Porting the macOS gaps is tracked in
[#29](https://github.com/birdayz/bruh/issues/29).

## Where platform code lives

Platform differences are selected where a module is declared, never inside a
function. Two shapes cover every case:

**One interface, an implementation per platform.** A `sys` module whose
`mod.rs` only picks a file; each file defines the same items, and callers use
`sys::...` without knowing which one they got:

```rust
// sys/mod.rs
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
```

Portable code both share stays in the parent module; system code Linux and
macOS share goes in `sys/unix.rs`, which `linux.rs` and `macos.rs` re-export or
build on (or `mod.rs` selects for `cfg(unix)` when the two do not differ). A module that is a single small difference may be one file
(`xattr.rs` with a `linux` and a `macos` inline module) rather than a
directory, but the rule is the same: the choice is one `cfg` per platform on a
module, not a `cfg` per statement.

**A feature that exists on one platform.** Its module is declared with the
`cfg` (`#[cfg(target_os = "linux")] mod sway;`) and its dependencies are
target-specific in `Cargo.toml`. When the rest of the program needs the
feature's interface anyway, an `unsupported.rs` beside it implements that
interface by reporting the feature unavailable on this platform, in words the
user can act on, linking the porting issue.

Not allowed outside `sys` files and declarations: `#[cfg(target_os)]` on
statements, blocks, fields or match arms; `if cfg!(...)` in logic; pairs of the
same function under opposite `cfg`s scattered through a module. `cfg(test)`
and a whole test file's `#![cfg(target_os = "linux")]` are fine.

## Verification

CI builds, lints and tests every commit on Linux (x86_64) and macOS (arm64);
release builds cover Linux arm64 and macOS x86_64 too (`docs/releasing.md`).
