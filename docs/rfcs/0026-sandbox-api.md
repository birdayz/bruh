# RFC 0026 — A standalone sandbox host and guest API

**Status:** implemented. Supersedes the control socket of
[RFC 0025](0025-runsc-compute.md) and the `bruh.compute.v1` framed protocol,
which Docker and Substrate no longer use and which is removed. The contract is
[`proto/bruh/sandbox/v1`](../../proto/bruh/sandbox/v1). The current desired
execution, status and recovery contract is
[`docs/specs/sandbox-controller.md`](../specs/sandbox-controller.md); it supersedes
the original synchronous lifecycle semantics.

## Decision

The sandbox host and the in-sandbox daemon become independent services with a
public ConnectRPC API. bruh is one client among others; a standalone CLI drives
everything without any bruh configuration, session or agent.

| Component | Was | Becomes |
|---|---|---|
| host daemon (root) | `bruh-runsc-hostd`, ad hoc JSON control socket | **`bruh-sandbox-hostd`**, `crates/sandbox-hostd` |
| guest daemon (in each sandbox) | `bruh-sandboxd`, `bruh.compute.v1` framed protocol | **`bruh-sandbox-guestd`**, `crates/sandbox-guestd` |
| API | — | `proto/bruh/sandbox/v1`, generated types and clients in `crates/sandbox-api` |
| CLI | — | **`bruh-sandbox`**, `crates/sandbox-cli` |
| bruh provider | `bruh-compute-runsc`, config key `runsc` | `bruh-compute-sandbox`, config key `sandbox_host` |

All services use ConnectRPC: one server answers the Connect protocol (JSON or
binary, HTTP/1.1 or HTTP/2), gRPC and gRPC-Web. `curl`, `grpcurl`, `buf curl` and
generated clients in any language work. Bidirectional and client streams need
HTTP/2; the Unix sockets speak h2c.

## Services

**`GuestService`** — served by guestd inside every sandbox on
`/run/bruh/guest.sock`:

- `Exec` (bidi): the first request starts a process (`argv` or a `bash -c`
  string, working directory, environment, timeout, optional pseudo-terminal);
  later requests carry stdin bytes, terminal resizes and signals. Half-closing the
  request stream closes stdin. Responses are events: `started`, `stdout`,
  `stderr` (merged into `stdout` under a terminal), and finally `exited` with exit
  code, signal, timeout and truncation flags. Cancelling the call, its timeout
  or a failure kills the process group. A process that exits on its own releases
  its group, as bruh's local shell does: background work it left behind
  (`nohup … &`, a `setsid` daemon, a dev server) keeps running as ordinary
  workload processes, until pause, suspension or deletion. `exited` comes only
  once stdout and stderr reach their end, so a background process that keeps
  them open holds the call open until the timeout kills it; background work
  redirects its output.
- `Run` (server stream): the same process events for a command with stdin given
  up front. It works over HTTP/1.1.
- `ReadFile` (server stream of chunks), `WriteFile` (client stream: a header,
  then chunks; the file is replaced atomically when the stream completes, so a
  cancelled write leaves it unchanged; an existing writable file in a directory
  the guest user cannot write is instead overwritten in place on completion, not
  atomically and visibly to its hard links), `MakeDirectory`.
- `GetGuest`, `Hold`, `Release`: status and the drain fence. `Hold` succeeds
  only when no other call is active and every call's cleanup has finished
  (the process groups of cancelled or timed-out calls dead, blocking file work
  returned; released background processes do not count), then refuses new work
  calls until the matching `Release`.

**Host services** — served by hostd on `/run/bruh-sandbox/hostd.sock`:

- `HostService.GetHost`: identity, versions, capabilities, capacity; optionally
  the full probe.
- `SandboxService`: `ReserveSandbox` (resolve and pin without provisioning; what
  bruh needs before saving a clone origin), `CreateSandbox` (reserves implicitly),
  `GetSandbox`, `ListSandboxes`, `DeleteSandbox`, `PauseSandbox`, `StartSandbox`,
  `SuspendSandbox`.
- `SnapshotService`: create (from a suspended sandbox, or live from a running
  or paused one), get, list, delete.
- `OperationService.GetOperation`: the recorded outcome of any mutation by ID.
- **`GuestService` proxy**: hostd serves the same `GuestService`. A call carrying
  the `bruh-sandbox-id` header (ID or name) is admitted against that sandbox's
  host-side fence and current-generation, exact-incarnation Ready condition,
  then forwarded to its guest. One client works directly against a
  guest or through a host. `Hold` and `Release` are not proxied: the host owns
  that fence.

## Semantics carried over

- Sandbox IDs are UUIDs. Callers may choose one; it is then the idempotency key
  for reserve, create and delete. An optional unique `name` (not UUID-shaped) and
  free-form `labels` make standalone use practical. Request fields that take a
  sandbox or snapshot accept an ID or a name.
- Pause, start and suspend take a `request_id` (the operation ID; generated when
  absent, which forfeits retry safety) and an optional `expected_revision`.
  Replay compares the original action, target and expected revision before
  current preconditions; matching intent returns the recorded disposition,
  conflicting intent is `aborted`. Replay does not accept another command or
  refresh the original operation's generation.
- Create, pause, start, suspend and delete durably accept their target before
  runtime/storage side effects; they may return before convergence. Inspect
  `Operation.outcome`: `ACCEPTED`, `CONVERGED`, `FAILED`, `SUPERSEDED`, and its
  accepted generation, then current sandbox status. Legacy operation state maps
  these to pending/completed/failed; superseded uses `aborted`. A newer accepted
  command explicitly supersedes an older pending operation, while terminal
  history remains immutable. Successful transport is not convergence or health.
- Errors use Connect codes: `not_found`, `already_exists`,
  `failed_precondition` (wrong state, not Ready, fenced), `aborted` (revision
  mismatch, conflicting `request_id`), `unavailable` (busy or unreachable),
  `resource_exhausted` (limits, pool space), `invalid_argument`, `unimplemented`,
  `internal`. Temporary reconciliation failures remain pending and retry without
  restoring earlier intent. A caller that loses a response polls `GetOperation`
  rather than generating a new request ID; timeout is not rollback or cancellation.
- Checkpoints and the filesystem model are detailed in RFC 0025 and the
  [hostd README](../../crates/sandbox-hostd/README.md). Controller semantics below
  replace the former RPC-driven lifecycle/recovery model.

## Desired execution and observed status

`Sandbox.spec.execution` is the durable target: Reserved, Running, Paused,
Suspended or Deleted. `Sandbox.generation` advances only when execution or
suspension mode changes. `revision` is a separate command CAS epoch advanced on
every newly accepted command, including same-target Start for fresh verification;
health/status publication changes neither. Clients compare `expected_revision`
with revision, not generation or status.

`Sandbox.status` carries `observed_generation`, `status_version`, observed `phase`,
`observed_at`, `incarnation_id` and structured conditions. `Ready` has
True/False/Unknown, reason, message, generation, incarnation and transition time.
True requires fresh exact-runtime ownership/liveness observation and a bounded
`GetGuest` round-trip on that incarnation's transport with no guest hold. Guest
status itself has no incarnation ID; the host binds its transport. Desired
Running, observed Running and matching generations are each insufficient.
Legacy `Sandbox.state` projects observed phase, not desired intent. Paused or
Suspended may converge with Ready False. Missing, Unknown or stale status is not
healthy. Reads, attach/connect, exec and file access never change execution or
implicitly Start a sandbox.

A bounded, per-sandbox-serialized reconciler reloads durable intent, retries
failures and periodically resyncs; runtime-exit and guest-failure notifications
are lossy, exact-incarnation hints only. Guest unreachability does not prove
runtime absence. Unknown observation, ownership/identity mismatch or a possibly
live but unresponsive guest blocks destructive replacement. Only confirmed exit
or absence, followed by exact-identity teardown proving the old writer gone,
permits a Running replacement. It reuses the current writable working set, never
silently rolls back to an older checkpoint or recreates empty files. Ordinary
exited Running execution recovers automatically without a daemon restart or
manual suspend/start cycle. A confirmed-dead filesystem suspension bypasses Hold
and seals retained files crash-consistently; live busy/unreachable state is not
permission to take that shortcut.

Startup deliberately uses replacement, not live adoption: admission closes,
recorded/planned incarnations are torn down by identity and durable targets and
current working sets survive. Running is re-established with a new incarnation;
a Paused target whose RAM is gone is Unsatisfied, never a freshly booted VM
pretending to retain processes. Interrupted suspension/deletion continues from
its durable target and owned identities. `KillMode=mixed` remains unchanged.
Restart/rollout therefore disrupts **all resident sandboxes on the host**, not
only the one under investigation. See the hostd README's
[rollout and verification procedure](../../crates/sandbox-hostd/README.md#controller-rollout-and-verification)
before any authorized installation/restart; these source contracts are not a
claim of deployment or live verification.

## Networking

`SandboxSpec.network` selects a mode per sandbox; `GetHost` lists the modes a
host offers.

- `NONE` (default): loopback only (`runsc --network=none`).
- `FULL`: outbound IPv4, like Docker's default bridge. Offered only when the
  operator enables it in the host config (`network.full: true`), because it
  changes the host's firewall. Each incarnation gets a network namespace and a
  veth pair on a host-private bridge (default `10.88.0.0/16`), gVisor's own
  network stack (`--network=sandbox`) over it, and source NAT out of the host's
  **uplinks**: the interfaces carrying an IPv4 default route, so the internet
  and the LAN on them. Nothing else is reachable: no host address (nor a port
  another ruleset DNATs on one, such as Docker's `-p`), no other local network
  (container bridges, VPN peers such as Tailscale), no other sandbox. Each
  bridge port is pinned to its sandbox's MAC and IP (no learning, static FDB,
  per-port source checks), since Docker sandboxes can send raw frames. Nothing
  connects in. DNS uses the host's
  upstream servers that are reachable through an uplink (not a host-local stub
  or a non-uplink network), bind-mounted read-only as `/etc/resolv.conf` so it
  is never part of a checkpoint. IPv6 is not offered.

The host owns its firewall state in dedicated nftables tables (`inet
bruh_sandbox` and `bridge bruh_sandbox`). Where another
ruleset drops forwarded traffic by default (Docker and Tailscale set the
`iptables` `FORWARD` policy to `DROP`), it also accepts its bridge's traffic
there, but only for bridge-to-uplink traffic and its replies, leaving every
other forwarding decision (Docker's included) to that ruleset. It re-asserts
its rules at startup, before each `FULL` launch and every 30 seconds (updating
the allowed uplinks when the host's default routes change).
Addresses are allocated per incarnation and released when the runtime stops;
startup removes namespaces, links and allocations no live incarnation owns.
The mode is part of the sandbox spec: a cold start keeps it, with a new address.
A clone is a storage copy only: the snapshot's root filesystem, which shares
the base image's unchanged blocks. Its network mode, resources, name and labels come from its own request
(`NONE` and the host defaults when omitted), so nothing, network access
included, is inherited from the snapshot's source.

## Replacing the Docker provider

The host must cover what the Docker provider (including DinD) is used for, from
another machine: remote use, Docker inside the sandbox, snapshots of running
sandboxes, port forwarding, mounts and locally built images. bruh's
`sandbox_host` provider takes the same endpoints and a `docker` setting, and
implements `snapshot` while connected (`snapshot_connected`), `forward_port` and
`mount` with the mechanisms below.

### Remote access over SSH

An endpoint may be `ssh://[user@]host[:port]` instead of a socket path. The
client runs `ssh -o BatchMode=yes [-p port] [user@]host bruh-sandbox dial-stdio`
and speaks the API over that process's stdin and stdout, one SSH process per
connection, as Docker's SSH contexts do. `dial-stdio` connects to the host's
socket on that machine (`--host`, default `HOST_SOCKET`), refusing a peer that is
not root, and copies bytes both ways. The user's SSH configuration, agent and
`known_hosts` apply; an unknown host key fails rather than being accepted.
hostd sees the SSH user's UID and admits it only if it is `allowed_uid`. Saved
records keep the host's ID, so a retargeted endpoint is refused as before. The
remote command can be changed where `bruh-sandbox` is not on the SSH user's
`PATH`.

### Docker inside a sandbox

`SandboxSpec.docker.enabled` runs a Docker engine inside the sandbox, as DinD did
with the Docker provider, but inside gVisor: privileged inside the sandbox, still
isolated from the host kernel. The operator enables it in the host config
(`docker.enabled`); it requires `NETWORK_MODE_FULL`.

- gVisor's requirements: the sandbox's init runs as root with Docker's capability
  set, `runsc --net-raw --allow-packet-socket-write`, dockerd with
  `--iptables=false --ip6tables=false` and the interface's MTU, IP forwarding and
  source NAT for nested containers set up inside the sandbox. Docker's embedded
  DNS uses legacy iptables even with daemon firewall management disabled. The
  pinned overlay supports gofer-backed uppers, so `/var/lib/docker` defaults to
  disk on the sandbox's root filesystem; nonzero `docker.storage_bytes` is an
  explicit RAM-backed tmpfs opt-in.
- guestd's init supervises dockerd as infrastructure (either exiting fails the
  sandbox) and runs `serve` as UID 1000 in dockerd's socket group.
  Commands get `DOCKER_HOST` and `TESTCONTAINERS_HOST_OVERRIDE=127.0.0.1`. The
  ready byte waits for the engine to answer.
- Disk-backed nested image/container data persists across cold starts and is
  included in crash-consistent filesystem snapshots, not process continuation.
  Explicit tmpfs storage counts against sandbox RAM, is excluded from snapshots
  and is empty after a cold start. Pausing keeps either store.
- The sandbox exposes gVisor's emulated cgroup v1 hierarchies: on v2, nested
  runc needs `BPF_CGROUP_DEVICE`, which gVisor lacks. Host cgroup-v2 limits
  remain authoritative. This is not full Kubernetes support: mandatory kubelet sysctls
  and nested limit enforcement are absent. A real Linux kernel backend is needed
  for stock local Kubernetes.

### Snapshots of running sandboxes

`CreateSnapshot` captures a running or paused sandbox without stopping it:
flush the guest's file writes, freeze the runtime, snapshot the root
filesystem's Btrfs subvolume, thaw. The freeze lasts milliseconds; processes and proxied
calls continue afterwards. The snapshot holds every write that completed before
the call started; writes racing it are included or not, as after a crash. gVisor
may hold written data in its own cache, so the host makes completed writes reach
the host's files before the freeze (by syncing the guest, or by running the rootfs
in a write-through file-access mode); the mechanism is the host's, the guarantee
is this one. Memory, processes and ephemeral mounts (including `/tmp` and an
explicitly RAM-backed Docker store) are not captured. The disk-backed Docker
store is included. A clone starts from that filesystem, not resumed processes.

### Port forwarding

`GuestService.Connect` opens a TCP connection from inside the sandbox and carries
its bytes both ways; the host proxies it like any guest call. Port forwarding is
client-side: `bruh-sandbox port-forward` and bruh's `forward_port` listen on the
controller's loopback and open one `Connect` per accepted connection. Over SSH
this forwards from the laptop into the sandbox.

### Mounts

Mounts need no API: the client runs `sshfs -o passive` with its stdin and stdout
connected to an interactive `Exec` of the image's `sftp-server` inside the
sandbox. `bruh-sandbox mount SB[:PATH] MOUNTPOINT` (read-only unless
`--read-write`) and bruh's `mount` do this; the mount ends with that process or
with `umount`. The image must contain an SFTP server; the controller needs sshfs.

### Local images

`docker-daemon:NAME[:TAG]` takes an image from the host's Docker engine (through
Skopeo), pinned by its image ID, so locally built images such as
`bruh-sandbox:dev` need no registry. Because it exposes every image in the
host's Docker engine to any client of hostd, it requires `docker_daemon_images:
true` in the host config (off by default). The image's `USER` is ignored:
commands run as UID 1000.

### Installation

`just sandbox-install` builds and installs `bruh-sandbox-hostd`, the static
`bruh-sandbox-guestd` and the systemd unit (as root), and `bruh-sandbox` into
`~/bin` (also needed on the host for SSH clients). The host's data directory is
on its Btrfs root filesystem; no loop device is involved. Installation does not
restart the service. Upgrade daemon and clients together: current clients require
structured current-generation Ready and treat a legacy host's missing status as
Unknown. Confirm the source/build artifact SHA-256, installed executable and
running `/proc/<MainPID>/exe` match before claiming the daemon runs that source;
a replaced file or its modification date alone proves neither deployment nor
behavior. Follow the hostd README's host-wide rollout procedure, with explicit
approval for the environment and every resident sandbox affected.

## Transport and authentication

hostd listens on a Unix socket and accepts peers whose `SO_PEERCRED` UID is root
or the configured `allowed_uid`. Clients refuse a socket whose peer is not root.
TCP with mutual TLS is a later addition, not part of v1.

hostd reaches a guest over a byte stream (`runsc exec … bruh-sandbox-guestd
connect` into the guest socket) carrying HTTP/2. It keeps one such connection per
running incarnation and multiplexes calls on it, rather than starting `runsc exec`
per call. Pausing or stopping the runtime drops that connection; nothing is
rebound or replayed across incarnations. Replacement also fences in-flight I/O
and cached old clients; their failure cannot be rebound to a newer guest or alter
its admission counters. Internal exact-incarnation readiness probes bypass public
admission while Ready is false; they do not change desired execution.

## CLI

`bruh-sandbox` needs only a host endpoint (default `/run/bruh-sandbox/hostd.sock`,
`--host` or `BRUH_SANDBOX_HOST`; a path, `unix://PATH` or `ssh://[user@]host[:port]`) or, for the guest commands, a guest socket
(`--guest`). Output is text by default and JSON with `--json`.

```text
bruh-sandbox host [--check]
bruh-sandbox top [SB] [--once] [--interval DUR]
bruh-sandbox create [--name N] [--image REF] [--cpu M] [--memory B] [--pids N]
                    [--network none|full] [--docker [--docker-storage B]]
                    [--from-snapshot S] [--label K=V]...
bruh-sandbox list | get SB | delete SB
bruh-sandbox pause SB | start SB | suspend SB   [--request-id U] [--expected-revision N]
bruh-sandbox exec SB [-i] [-t] [--cwd D] [--env K=V]... [--timeout DUR] -- CMD...
bruh-sandbox shell SB                            # exec -it bash -l
bruh-sandbox cp SRC DST                          # SB:/path on either side; - is stdio
bruh-sandbox mkdir SB PATH
bruh-sandbox snapshot create SB NAME | list | get S | delete S   # create: live when running
bruh-sandbox operation get ID
bruh-sandbox port-forward SB [ADDR:]LOCAL_PORT:REMOTE_PORT...
bruh-sandbox mount SB[:PATH] MOUNTPOINT [--read-write] | umount MOUNTPOINT
bruh-sandbox dial-stdio                            # run by ssh:// clients
```

`exec -it` on a terminal puts it in raw mode (without `-i` there would be nowhere
to send Ctrl-C), `-t` forwards `SIGWINCH` as resizes, and `exec` exits with the
remote exit code (128 + signal when killed). Lifecycle commands distinguish
converged (exit 0), accepted/pending (exit 2) and failed/superseded (exit 1);
inspect `operation get ID` and current status rather than treating acceptance as
readiness.

## Migration

1. `bruh-sandboxd` was renamed `bruh-sandbox-guestd`; no `bruh-sandboxd` name or
   symlink remains. Images and Substrate actors built before the rename must be
   rebuilt and their sandboxes recreated.
2. hostd, the CLI and the bruh provider moved to the new API. The provider's
   config key changed from `runsc` to `sandbox_host`; development catalogs and
   controller journal entries from RFC 0025 are not migrated (unreadable
   journal entries are skipped, never blocking other providers).
3. Docker and Substrate use `GuestService` over their existing byte bridges
   (`docker exec` stdio, the Substrate WebSocket), which carry HTTP/2. The framed
   protocol, its client and the legacy `/run/bruh/control.sock` are removed.

The desired-execution controller adds fields compatibly to the current catalog
profile; it does not add migration for the unsupported RFC 0025/OverlayFS
catalogs above. For a current-profile record without an explicit target, startup
infers intent once from a recorded pending lifecycle action, otherwise from its
observed phase. Legacy revision initializes generation once; afterward revision
is the command epoch and generation changes only for a target/mode change. A
legacy recovery-required record without actionable intent conservatively becomes
Suspended, not presumed Running. Original operation intents/results remain
replay-compatible, including legacy intent shapes; terminal history is not
rewritten from current health. Roll out clients with the daemon because absence
of the new status is Unknown, not permission to guess Ready or silently Start.

## Not in v1

TCP/mTLS, IPv6 and inbound ports for `FULL` networking, egress allowlists,
archive/evict/hydrate, memory suspension, directory transfer in `cp` (files
only), and authorization finer than the socket.
