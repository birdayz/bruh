# bruh-sandbox-guestd

The daemon inside every sandbox ([RFC 0026](../../docs/rfcs/0026-sandbox-api.md)).
It serves `GuestService` (`proto/bruh/sandbox/v1/guest.proto`) on a private Unix
socket and, for Substrate, over an authenticated WebSocket. It holds no
controller credentials and runs no model code.

## Commands

```text
bruh-sandbox-guestd serve [--ready-fd N] [--vsock PORT | GUEST_SOCKET]
bruh-sandbox-guestd init  [--ready-fd N] [--docker [--docker-storage BYTES]] [--vsock PORT | GUEST_SOCKET]
bruh-sandbox-guestd connect [SOCKET]
bruh-sandbox-guestd serve-http [IP:port]
/init, then bruh-sandbox-guestd vm-boot   (PID 1 of a Firecracker microVM)
```

- `serve` listens on the guest socket (default `/run/bruh/guest.sock`), mode
  0600. A socket path that is a live listener, is inaccessible, or is not a
  socket is never unlinked; only a stale socket (`ECONNREFUSED`) is replaced, and
  on exit only the inode the daemon bound is removed.
- `init` is PID 1 in a runsc sandbox: it starts `serve`, forwards termination
  signals, escalates to SIGKILL after five seconds, and alone reaps orphans.
  Started as root, it runs `serve` as UID/GID 1000 whatever the image's `USER`;
  otherwise as itself. `serve` inherits init's environment.
- `init --docker` (root only) first runs a Docker engine as infrastructure:
  `/var/lib/docker` on the root filesystem by default (zero or omitted
  `--docker-storage`), or an ephemeral tmpfs when a nonzero size is explicitly
  requested. The default store persists across cold starts and is included in
  filesystem snapshots (live capture is crash-consistent, not process memory
  or application-consistent state). A tmpfs store counts against sandbox RAM,
  is excluded from snapshots and is empty on cold start; the host requires at
  least 64 MiB and at most the sandbox memory limit. Init prepares IP forwarding,
  source NAT for nested containers on the default interface (`iptables-legacy`,
  else `iptables`), removes stale engine PID files, then runs `dockerd --iptables=false
  --ip6tables=false --mtu=<interface MTU>` on `/var/run/docker.sock` owned by
  the image's `docker` group (else GID 1000). `serve` starts only once the
  engine answers `/_ping` (at most 60 s), in that group, with `DOCKER_HOST` and
  `TESTCONTAINERS_HOST_OVERRIDE=127.0.0.1`. Either exiting stops the other and
  ends init.
- `--ready-fd N` takes the write end of a pipe; `serve` writes one byte `R` once
  the socket listens and closes it. Any failure before that is EOF.
- `connect SOCKET` (default the guest socket) is a protocol-agnostic byte pipe
  between stdio and a Unix socket. Sandbox hosts run HTTP/2 over it:
  `runsc exec … /opt/bruh/bruh-sandbox-guestd connect /run/bruh/guest.sock`,
  `docker exec -i … bruh-sandbox-guestd connect /run/bruh/guest.sock`.
- `--vsock PORT` listens on that `AF_VSOCK` port instead of a socket path
  (inside a microVM, where hostd dials Firecracker's vsock device).
- As the initramfs's `/init` (PID 1 of a microVM), guestd mounts the root
  drive, copies itself to `/opt/bruh`, switches the root and re-executes as
  `vm-boot`, which mounts the API filesystems, applies the boot config from
  the config drive (hostname, environment, `eth0`, DNS), listens on the power
  port and runs `init --vsock 1024`; on exit it stops everything, syncs and
  reboots, which ends the VM. hostd's README ("Firecracker runtime")
  specifies the boot; `bruh_sandbox_api::vm` the config. guestd remains PID 1,
  including when host-side memory ballooning is enabled. Its root control port
  (vsock 1025) accepts `memory-stats <32 lowercase hex nonce>\n` and returns one
  JSON line echoing that nonce with fresh `total_bytes`, `available_bytes` from
  `/proc/meminfo` and cumulative `major_faults` from `/proc/vmstat`. It never
  caches these observations or substitutes free memory for available memory;
  malformed requests or missing/invalid kernel counters fail closed.
- `serve-http` is Substrate's transport: `GET /bruh/v1/session` upgrades an
  authenticated WebSocket whose binary messages carry one HTTP/2 GuestService
  connection; `/bruh/v1/idle` and `/bruh/v1/checkpoint/{uuid}` are its drain
  fence (see the Substrate README). It reads `BRUH_SANDBOX_TOKEN` /
  `BRUH_SANDBOX_TOKEN_FILE` and `BRUH_SANDBOX_ACTOR_UID_FILE` at startup,
  removes them from its environment before spawning workload processes, and marks
  itself non-dumpable (`PR_SET_DUMPABLE = 0`) against unprivileged same-UID
  `/proc` inspection (this does not block root inside an actor with setuid
  `sudo`). Sessions answer `Hold`/`Release` with `unimplemented`; their calls
  share one call gate with the checkpoint fence.

The `bruh.compute.v1` framed protocol and its `/run/bruh/control.sock` are gone.

The Docker image installs the binary as `/usr/local/bin/bruh-sandbox-guestd`.
`bruh-sandbox-hostd` mounts a static musl build read-only at
`/opt/bruh/bruh-sandbox-guestd`:

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc CC_x86_64_unknown_linux_musl=musl-gcc \
cargo rustc --release -p bruh-sandbox-guestd --bin bruh-sandbox-guestd \
  --target x86_64-unknown-linux-musl -- -C target-feature=+crt-static -C link-arg=-Wl,--no-dynamic-linker
```

The result has no `PT_INTERP` and no `DT_NEEDED` (zstd, pulled in by the shared
API crate, compiles with `musl-gcc`).

## Development images

`crates/sandbox-guestd/Dockerfile` builds `bruh-sandbox:dev`, a development base
with Git, curl, CA certificates, build tools and an OpenSSH SFTP server for
`bruh sandbox mount`. UID/GID 1000 has a `sandbox` passwd entry and
`/home/sandbox`; commands do not need root merely to resolve their username or
write their home directory. OpenSSH is installed but not started, and generated
host keys are removed. The image contains no controller credentials or host
Docker socket. It installs `sudo` and grants `sandbox` passwordless guest-root
access by default; no create-time flag is needed. In Firecracker, the VM is the
isolation boundary: `sudo apt-get install …` changes only that guest, never the
workstation. The runtime must permit setuid elevation (gVisor's
`no_new_privileges` policy still applies). Custom images must supply their own
`sudo` package and policy. Rebuilding the image does not retrofit existing
sandboxes or snapshots.

The image sets `HOME=/home/sandbox` and `TMPDIR=/var/tmp`. `/var/tmp` is mode
1777 on the sandbox's root filesystem, so Go and other large builds put temporary
compiler/linker output on sandbox disk. Under `bruh-sandbox-hostd`, `/var/tmp`
persists across cold starts and is included in filesystem snapshots; `/tmp` is a
separate disk-backed temporary mount for each runtime incarnation, excluded from
snapshots and reset on cold start. Both consume host disk rather than sandbox RAM.
Commands may explicitly override `TMPDIR`; changing the image does not upgrade
existing sandboxes or snapshots.

The optional `crates/compute-docker/dind/Dockerfile` derivative,
`bruh-sandbox-dind:dev`, inherits that baseline and adds `dockerd`, the Docker
client and `iptables`. It selects the legacy `iptables`/`ip6tables` alternatives:
Moby's embedded DNS calls iptables even with `--iptables=false`, and the nftables
backend needs a netlink protocol unavailable in the supported gVisor runtime.
This does not enable Docker's firewall management: the guest still prepares its
own source NAT and starts the daemon with `--iptables=false --ip6tables=false`.
Both image builds check their required binaries without starting any daemon. Build them explicitly on the Docker daemon that will supply
the images, from the repository root:

```sh
just sandbox-image <docker-context>
just sandbox-dind-image <docker-context>
```

Here `<docker-context>` is an operator-configured Docker context. For
`bruh-sandbox-hostd`, importing those daemon-local images requires the host's
`docker_daemon_images: true` opt-in. Run the client locally; SSH carries the API,
not your shell command:

```sh
bruh sandbox --host 'ssh://user@vm-host' create --name dev --image docker-daemon:bruh-sandbox:dev --network full --memory 4G
bruh sandbox --host 'ssh://user@vm-host' exec dev --shell 'printf "%s\n" "$HOME" "$TMPDIR"; git --version; curl --version'
bruh sandbox --host 'ssh://user@vm-host' create --name dind --image docker-daemon:bruh-sandbox-dind:dev --network full --memory 4G --docker
bruh sandbox --host 'ssh://user@vm-host' exec dind -- docker info
```

A host must advertise Docker support, and `--docker` requires `--network full`.
The host starts the private engine as infrastructure; ordinary workload commands
still run as UID/GID 1000. With zero or omitted `--docker-storage`, the nested
Docker store is disk-backed, survives cold starts and is included in filesystem
snapshots. A live snapshot is crash-consistent: stop or quiesce applications if
they need a consistent backup. An explicit nonzero `--docker-storage` instead
selects an ephemeral RAM-backed store (64 MiB minimum, no larger than sandbox
RAM), which is excluded from snapshots and empty on cold start. This flag never
mounts the host's Docker socket or installs missing packages. When using bruh's separate Docker computer provider instead, DinD also
requires explicit `dind: true` and `privileged: true`; that privileged mode is for
trusted workloads and weakens host isolation.

## GuestService

One ConnectRPC server answers Connect (JSON or binary), gRPC and gRPC-Web over
h2c or HTTP/1.1. `Exec`, `WriteFile` and `Connect` stream requests and need
HTTP/2. Each connection is served by its own task; at most 64 connections are
served at once (more are closed), and a failed `accept` (for example, file
descriptors exhausted for a moment) is logged and retried, never a reason to end
running calls. HTTP/2 keepalive pings (10 s, 20 s timeout) drop a silent peer.
Their timer counts in steps of 1 s, each started when the last ends: freezing
the guest (`runsc pause` for a live snapshot) moves its monotonic clock forward
by the freeze, and a ping in flight then keeps all but one step of its timeout
for the peer to answer after the thaw.
Request messages are limited to ConnectRPC's default 4 MiB, so `Run` stdin and
each `WriteFile` chunk must stay below that.

### Processes

- `argv` (searched in `PATH`) or `shell` (`bash -c`), exactly one; otherwise
  `invalid_argument`. The working directory defaults to `/workspace` and must be
  absolute. `environment` is added to the daemon's own environment.
- Without a terminal the process gets pipes and its own process group. With
  `terminal` (Exec only), it gets a fresh PTY as controlling terminal in a new
  session (`setsid`, `TIOCSCTTY`), the requested size, `TERM` (default
  `xterm-256color`), and stderr shares stdout.
- Exec stdin bytes are written as they arrive; half-closing the request stream
  closes stdin. Under a terminal there is no separate input to close, so the
  terminal's EOF character (`VEOF`, normally ^D) is written instead. A process
  that closed its stdin silently discards later input. `resize` without a
  terminal is ignored; `signal` outside 1..=64 fails the call with
  `invalid_argument`; a second `start` fails the call too.
- Signals go to the process group (`kill(-pgid)`); under a terminal, to its
  foreground process group (`tcgetpgrp`), as from a keyboard.
- The stream ends after the leader has exited **and** stdout/stderr reached EOF
  (a background job holding the output open keeps the call running, as with
  `docker exec`). A leader that exited on its own **releases** its group:
  background processes it left keep running, as with bruh's local shell, and no
  longer count as the call's. `exited` carries `exit_code` (128 + signal when
  killed), `signal`, `timed_out`, `output_truncated`.
- `timeout_ms` kills the group, reaps the leader and drains the group (`/proc`
  shows no live member) before `exited` is sent with `timed_out`; output still
  buffered in the pipes is discarded.
- `output_limit_bytes` caps stdout + stderr together; later output is read and
  discarded so the process is not blocked. 0 streams everything under flow
  control: a slow reader blocks the process on its pipe.
- Cancelling the call (client cancel, dropped connection), a failure or daemon
  shutdown kills and drains the group the same way.
- A terminal process leads its own session, and a job-control shell in it gives
  each job its own process group. Killing and draining such a process cover its
  whole session (every process whose session ID is the leader's), not just the
  leader's group. A process that starts a new session of its own escapes, as
  one that leaves its process group does without a terminal.
- Spawn failures are call errors (`not_found`, `permission_denied`, …), not
  events.

### Files

Paths must be absolute. Symlinks inside the sandbox are followed, as by
`open(2)`: the sandbox, not this daemon, is the security boundary.

- `ReadFile`: an ordinary read opens the file before answering, so a missing
  file is `not_found` and a directory `failed_precondition`; chunks are at most
  64 KiB. With `probe_entry`, the guest instead checks the directory entry
  without opening it or following a final symlink and returns one `entry_exists`
  result. Only `NotFound` yields `false`; other filesystem errors fail the
  check. `GetGuest.read_entry_probe` advertises support for this mode.
- `WriteFile`: the header first, data after. The path's final symlinks are
  resolved first (at most 40, relative ones against the link's directory), so a
  write to a link writes its target, a dangling link creates its target, and a
  link loop is `failed_precondition`; `create_parents` creates the resolved
  target's missing directories. Unless appending, data goes to a hidden
  temporary file (`.bruh-write-<pid>-<n>`) in the resolved target's directory
  (`create_new`, mode set exactly with `fchmod`), which is fsynced and renamed
  over the target when the stream completes; the directory is then fsynced. A
  cancelled or failed write removes the temporary file and leaves the target
  unchanged. The rename gives the path a new inode: other hard links to the old
  file keep the old contents (safer than rewriting a file shared with, say, a
  package store), and the file is owned by the workload user. `mode` 0 means the
  replaced file's permission bits, or 0644 for a new file. If the directory is
  not writable but the file exists and is, the data is staged in an unlinked
  file in the temporary directory (`$TMPDIR`, else `/tmp`); when the stream
  completes, the file is truncated and rewritten from it in place, as
  `open(2)` would. A cancelled write leaves it unchanged, but the rewrite is
  not atomic, keeps the inode (hard links see it) and ignores `mode`. A new
  file in such a directory is `permission_denied`. `append` opens the file with
  `O_APPEND` (creating it with `mode` if missing) and is not atomic.
- `MakeDirectory`: `parents` is `mkdir -p`; otherwise an existing path is
  `already_exists`.

### Connect

`Connect` opens a TCP connection from inside the sandbox (port 1..=65535,
else `invalid_argument`). An empty host tries IPv4 loopback `127.0.0.1` first,
then IPv6 loopback `::1` if IPv4 fails, without DNS. Both attempts share one
10-second deadline. An explicit host uses only the requested destination,
without this loopback fallback. Refused, unreachable or timed out is
`unavailable`, before any response. The first
response is `connected`, then bytes flow both ways. Half-closing the request
stream shuts down the socket's write side; the call ends at the peer's EOF.
Cancelling the call closes the socket. It counts as active until the socket is
closed.

### Drain fence

Every work call holds an admission until its cleanup is done: a process call
until its leader is reaped and, unless it exited on its own, its group is
drained; a file call until every `spawn_blocking` it started has returned (each
blocking closure owns a clone of the admission, so even a cancelled call blocked
in `open(2)` on a FIFO keeps counting); a `Connect` until its socket is closed.
Processes released by a call that exited on its own do not count: `Hold` can
succeed while they run.

- `GetGuest`: version, active calls, holding token, and `read_entry_probe`
  (`ReadFile` with `probe_entry` is understood).
- `Hold(token)`: the token must be a UUID (normalized to lowercase). Same token:
  succeeds again. Another token holds: `failed_precondition`. Anything active:
  `unavailable`. Otherwise the guest is held.
- `Release(token)`: unheld or matching token: succeeds; other token:
  `failed_precondition`.
- While held, work calls fail with `unavailable`. The fence lives in memory only; the host owns durable admission and
  recovery.

On SIGTERM the daemon stops accepting, closes connections, kills running
processes and exits once nothing is active.

## Tests

`cargo test -p bruh-sandbox-guestd` runs offline as an ordinary user:
`tests/guest.rs` drives an in-process server through the generated client
(keepalive over in-memory pipes, under paused time);
`tests/drain.rs`, `tests/ready.rs` and `tests/bridge.rs` run the binary
(drain under `Hold`, SIGTERM cleanup, readiness byte, the `connect` bridge with
HTTP/2 and an HTTP/1.1 Connect call). The Substrate WebSocket transport is
tested in `crates/compute-substrate` against this crate's router.
