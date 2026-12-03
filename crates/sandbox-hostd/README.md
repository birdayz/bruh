# bruh-sandbox-hostd

A root sandbox host that runs sandboxes with gVisor's `runsc` directly — no
Docker daemon or containerd — or, where enabled, in Firecracker microVMs with
their own Linux kernel ([below](#firecracker-runtime)), and serves the RFC 0026 host API
([`proto/bruh/sandbox/v1/host.proto`](../../proto/bruh/sandbox/v1/host.proto))
plus a `GuestService` proxy on a local Unix socket. Interface decision:
[RFC 0026](../../docs/rfcs/0026-sandbox-api.md); storage and runtime design:
[RFC 0025](../../docs/rfcs/0025-runsc-compute.md). Clients: the `bruh sandbox`
CLI (`crates/sandbox-cli`) and bruh's `sandbox_host` provider
(`crates/compute-sandbox`), both through `bruh_sandbox_api::client::Channel`.
The desired-execution and recovery contract is
[`docs/specs/sandbox-controller.md`](../../docs/specs/sandbox-controller.md).

```text
OCI image (digest or local image ID) -> read-only Btrfs base subvolume
    -- writable snapshot --> working set: its bundle/rootfs is runsc's rootfs, in place
                                          (systrap, --overlay2=none, gofer)
    managed mounts: /opt/bruh (read-only guestd), /run/bruh (tmpfs),
                    /etc/resolv.conf (read-only, FULL), /sys/fs/cgroup (Docker)
```

## Storage (profile `btrfs-snapshot-v1`)

A **working set** is a writable Btrfs snapshot of the image's base subvolume,
and the sandbox's root filesystem is that snapshot's `bundle/rootfs`, handed to
runsc directly: no host mount, no copy-up. Btrfs shares every unchanged extent
with the base, so a sandbox costs only what it changes. A **checkpoint** is a
read-only snapshot of a working set; a **clone** (start from suspended, create
from a snapshot) is a writable snapshot of a checkpoint. Each is one
subvolume, so inode numbers are unique.

Btrfs ioctls succeed on any nonnegative return, not only zero; hostd retries
`EINTR` and preserves every other kernel error.

Why not OverlayFS (the former `btrfs-overlay-v1`, RFC 0025's amendment): the
base and the working set were different subvolumes of one Btrfs filesystem, so
OverlayFS treated them as one filesystem (`xino` is ignored) and reported the
same `(st_dev, st_ino)` for unrelated files of the two layers; gVisor's gofer
identifies files by that pair and served base files in place of new ones (a
new file read back as the base's `/lib64` symlink; cargo and nested Docker
failed). Objects of that profile are refused with a message naming it; nothing
is migrated.

What the host writes into a working set: `/workspace` and the workload's home
(owned by UID/GID 1000) and empty mount-point directories (`/opt/bruh`, `/run/bruh`,
`/proc`, `/dev/pts`, `/dev/shm`, `/sys`, `/tmp`); runsc may add an empty
`/etc/resolv.conf` stub for a FULL sandbox. Managed files (the guest daemon,
DNS settings) are read-only or ephemeral mounts and never reach the working set
or a checkpoint. Service metadata (`.bruh-storage.json`, the image's OCI blobs
and `base.json`, inherited from the base snapshot) sits at the subvolume root,
beside `bundle/rootfs`, where the guest cannot see it.

Workload `HOME`, `USER` and `LOGNAME` match the image's unique UID-1000,
GID-1000 `/etc/passwd` account, or `agent` at `/home/agent` when absent. Hostd
reads a bounded regular passwd file through no-follow directory descriptors,
never the host's account database. Invalid or ambiguous accounts, unsafe home
paths and symlinks are rejected; home preparation never recursively chowns the
image or changes its account files.

A checkpoint is not a separate user layer any more: it is the whole root
filesystem, CoW-shared with the base. It cannot be rebased onto another base;
an archive (not implemented) would be a `btrfs send -p <base>` stream.

## Parts

| Module | Owns |
|---|---|
| `service.rs`, `main.rs` | the socket, `SO_PEERCRED` admission, ConnectRPC services (Connect, gRPC, gRPC-Web over HTTP/1.1 and h2c) |
| `host.rs`, `controller_host.rs` | reservations, durable execution targets, reconciliation, snapshots and recovery; short catalog authority sections only |
| `controller.rs` | bounded per-sandbox work scheduling, retries, runtime/guest hints and periodic resync |
| `guest.rs` | per-incarnation guest connections, proxied-call admission and drain |
| `records.rs` | catalog records, names, labels, spec validation, API conversion |
| `error.rs` | typed failures and their Connect codes |
| `catalog.rs` | SQLite (WAL, `synchronous=FULL`): records, reference pins, operation deduplication |
| `storage.rs` | Btrfs working sets, checkpoints and clones (profile `btrfs-snapshot-v1`) |
| `images.rs` | digest-pinned registry and local (`docker-daemon:`) image resolution (Skopeo) and OCI-aware unpack (umoci) into read-only bases |
| `network.rs` | FULL networking: namespaces, veth pairs, the bridge, the firewall |
| `runtime.rs` | OCI bundles, `runsc` processes, cgroups, the guest bridge |
| `firecracker.rs` | microVMs: jails, root disks, the boot, cgroups, vsock ([Firecracker runtime](#firecracker-runtime)) |
| `backend.rs` | what the engine needs of storage, images and the runtimes, as traits (fakes in its tests) |

Inside every sandbox, `bruh-sandbox-guestd init --ready-fd 3` is PID 1 (UID
1000, no capabilities; root with Docker's capabilities only for a Docker
sandbox): it reaps orphans and supervises `serve`, which listens on
`/run/bruh/guest.sock` and runs every command as UID 1000.


Clients never receive host paths below the data directory (error messages name
it `<data_dir>`; the unredacted chain of an internal error goes to the journal),
Btrfs IDs, registry credentials or a `runsc` control channel. `Channel::host` refuses a socket whose peer is not UID 0; hostd
accepts only root and the configured `allowed_uid`.

## Host requirements

- Linux x86_64, cgroup v2 with `cpu memory pids` delegable, and a Btrfs
  filesystem for `data_dir` (`just sandbox-install` uses the root filesystem).
- For `docker-daemon:` images: the host's Docker engine on
  `/var/run/docker.sock` (served by root).
- gVisor `release-20261026.0` with its `gvisor-bin/` sidecars (hostd checks the
  exact version), Skopeo and umoci. Btrfs and mounts are driven through ioctls
  and syscalls; btrfs-progs is only useful for inspection.
- A root-owned, statically linked `bruh-sandbox-guestd` (no `PT_INTERP`, no
  `DT_NEEDED`), sealed by digest into `data_dir/managed/assets` at startup:

  ```sh
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo rustc --release -p bruh-sandbox-guestd --bin bruh-sandbox-guestd --target x86_64-unknown-linux-musl \
    -- -C target-feature=+crt-static -C link-arg=-Wl,--no-dynamic-linker
  install -o root -g root -m 0755 target/x86_64-unknown-linux-musl/release/bruh-sandbox-guestd \
    /usr/local/libexec/bruh-sandbox-guestd
  ```

`scripts/bootstrap-arch-dev.sh` installs the tooling on an Arch workstation. Its
`--dev-root-hours` option is a development convenience that delegates **full
root** for a bounded time; never use it on a shared host.

## Configuration

`/etc/bruh/sandbox-hostd.json`, root-owned `0600` (`--config PATH` overrides the
path). Every field is optional; these are the defaults:

```json
{
  "data_dir": "/var/lib/bruh-sandbox",
  "socket": "/run/bruh-sandbox/hostd.sock",
  "allowed_uid": null,
  "guestd": "/usr/local/libexec/bruh-sandbox-guestd",
  "runsc": "/usr/local/bin/runsc",
  "firecracker": null,
  "runtime": "gvisor",
  "cgroup_parent": null,
  "resource_pool": null,
  "max_sandboxes": 32,
  "minimum_free_bytes": 536870912,
  "default_cpu_millis": 1000,
  "default_memory_bytes": 2147483648,
  "default_pids_limit": 4096,
  "network": {
    "full": false,
    "subnet": "10.88.0.0/16",
    "bridge": "bruh-sb0",
    "dns": []
  },
  "docker": {"enabled": false},
  "docker_daemon_images": false
}
```

`allowed_uid` is the one unprivileged user allowed on the socket (the socket is
chowned to it, mode `0600`); without it only root may connect. `runsc: null`
disables the runsc runtime; a `firecracker` object enables microVMs
([Firecracker runtime](#firecracker-runtime)); `runtime` is the default for
specs that name none, and must be enabled. The `default_*`
resources fill a spec's zero fields. `cgroup_parent` null means "the delegated
cgroup this service runs in". `network.full` offers `NETWORK_MODE_FULL`, which
changes the host's firewall (see [Networking](#networking)); `network.dns`
overrides the upstream DNS servers (IPv4, at most three); `network.subnet`
must lie inside one RFC 1918 block. `docker_daemon_images` accepts
`docker-daemon:` images: hostd, as root, exports them from this host's Docker
engine, so it gives `allowed_uid` read access to every image in that engine,
whether or not that user may use Docker itself. Enable it only where that user
may (on a workstation whose user is in the `docker` group, nothing changes).

### Resource requests, hard limits and burst

`resource_pool` is opt-in; null keeps the existing per-sandbox hard limits and
rejects explicit resource requests. To enable bounded overbooking, configure
`{"cpu_millis": 8000, "memory_bytes": 17179869184,
"minimum_available_bytes": 1073741824}`. CPU and memory budgets are required,
positive hard caps; RAM must be at least 128 MiB and a multiple of 4096 bytes.
The positive host MemAvailable floor defaults to 1 GiB. Startup refuses a RAM
budget larger than physical RAM or any finite ancestor cgroup RAM limit, minus
that floor. Leave adequate additional memory headroom for hostd, the OS and
other workloads outside this pool. Caps and an admission floor cannot guarantee
against host OOM if unrelated workloads grow later.

Sandbox `resources.cpu_millis` and `memory_bytes` remain **hard limits**.
`cpu_request_millis` and `memory_request_bytes` are baseline admission requests;
zero means the corresponding effective hard limit (including old records).
Positive requests must not exceed their limits. Effective limits and requests
are frozen at reservation and returned as `effective_resources`; original intent
retains zeros for exact retries. Memory-checkpoint clones inherit requests as
well as limits and reject different values.

The host serializes create/start admission: active baseline requests must fit
both budgets, including Firecracker's configured VMM memory allowance. Running,
paused, creating and uncertain owned incarnations count; reserved, cleanly
suspended and deleted sandboxes do not. Starting again repeats admission.
Admission also refuses below the host MemAvailable floor, with
`resource_exhausted`, before accepting the lifecycle operation. CPU limits may
sum to more than the pool, requests may not. Memory limits, with Firecracker's
VMM allowance, must also fit the pool's `memory.high` (90% of its budget):
guests fill their RAM with page cache, and with swap disabled a pool past
`memory.high` throttles every incarnation in it until guests stall. An operator
who has made that safe (swap, or workloads with small caches) can set
`"memory_overbooking": true` in `resource_pool` to admit memory limits beyond
it again; requests still must fit. Host status reports pool budgets and
active request/limit sums; `resource_requests` is advertised only when enabled.
`HostService.Top` (`bruh sandbox top [SB]`) reads the pool and per-incarnation
cgroups and Firecracker VMM state on the host without contacting any guest, so
stalled or paused sandboxes remain observable; when a single running sandbox is
named, the CLI also probes its guest (`ReadFile` on `/proc` and `/sys`, plus a
short `ps`) under a short deadline and reports `guest unresponsive` if it times
out.

The delegated parent's `pool` child contains runtime cgroups, while hostd's
`manager` stays outside. Pool `cpu.max` and `memory.max` enforce the budgets,
`memory.high` is 90% of the memory budget, swap is disabled and
`memory.oom.group=0` keeps pool OOM selection per incarnation. Each incarnation
retains its hard caps and `memory.oom.group=1`, gets `memory.low` equal to its
request (plus VMM allowance for Firecracker, rounded down to kernel pages), and proportional `cpu.weight`
(OCI CPU shares for gVisor). CPU weight is a relative share, not guaranteed
cores. There is no per-sandbox `memory.high` at the request: idle budget can be
used up to the hard limit. The pool is containment, not a guarantee that all
limits can be used simultaneously: aggregate working sets can cause throttling,
reclaim or a sandbox OOM. Overbooking is bounded by the configured hard pool,
and memory limits are not overbooked past `memory.high` unless opted in.
Demand-backed guest RAM does **not** automatically return touched pages to the
host. The opt-in Firecracker balloon controller described below cooperates with
the guest to reclaim unused RAM; it is not a guarantee that every guest can
burst simultaneously, and it does not replace the pool or host safety floor.

Changing pool configuration does not migrate existing runtime cgroups. Startup
recovery recognizes only the original and `pool` children of the same delegated
parent, validates their persisted identity, and stops them before serving.
Do not change the delegated parent while it owns incarnations.

Run it as [`dist/bruh-sandbox-hostd.service`](dist/bruh-sandbox-hostd.service):
`Delegate=yes` (hostd moves itself into a `manager` child cgroup and creates one
cgroup per incarnation beside it) and `KillMode=mixed`. Its hardening leaves out
everything that breaks namespaces, mounts and image unpacking; the comments say
which. For development, a transient unit does the same:

```sh
systemd-run --unit=bruh-sandbox-hostd-dev -p Delegate=yes -p KillMode=mixed \
  -E BRUH_RUNSC_TIMING=1 /usr/local/libexec/bruh-sandbox-hostd --config /etc/bruh/sandbox-hostd-dev.json
```

Startup probes the filesystem profile (a writable snapshot of a read-only
subvolume must leave it unchanged), the image tooling and the pinned runtime,
then refuses to serve if any fails. `GetHost{check: true}`
runs the same probe on demand and reports a failure in `check_error`.

Catalogs of earlier development hosts (schema 1, RFC 0025; schema 2, the
OverlayFS profile) are not migrated; point `data_dir` at a fresh directory.

### Installation

`just sandbox-install` ([`scripts/install.sh`](scripts/install.sh)), run as the
user who will use the host: builds the release hostd, the static musl guestd
and the CLI; installs hostd and guestd to `/usr/local/libexec` (root-owned,
via sudo) and the unit to `/etc/systemd/system`; writes
`/etc/bruh/sandbox-hostd.json` only if it is absent (`data_dir`
`/var/lib/bruh-sandbox`, which requires the filesystem that will hold it — the
nearest existing ancestor — to be Btrfs, checked before anything is installed;
`allowed_uid` the invoking user; `network.full`, `docker.enabled` and
`docker_daemon_images` false, to opt into); and
installs `~/bin/bruh` (also what SSH clients run on this machine, as
`bruh sandbox dial-stdio`). A temporary `~/bin/bruh-sandbox` launcher forwards
to `bruh sandbox`, keeping explicit legacy remote commands working. It never
starts or restarts the service; it prints how. It does not install Firecracker,
its jailer or a guest kernel, enable the Firecracker runtime, or delete existing
sandboxes or snapshots. Those are separate operator setup steps.

### Controller rollout and verification

A source change, successful build or replaced executable does not prove which
code a running host serves. Before claiming a deployment, record the source
commit and any uncommitted patch, build command/environment and artifact SHA-256;
match that artifact to both the installed executable and the running daemon's
`/proc/<MainPID>/exe`. Check the unit's `ExecStart`, configuration/data directory,
`MainPID`, delegated cgroup and `KillMode`, rather than assuming a familiar path
or a binary modification date identifies its source. Verify the CLI/provider
builds too. An installed file can differ from a process still running the old
inode. Run builds and tests only in an explicitly approved environment.

**A daemon restart affects every resident sandbox on that host**, not only the
sandbox being repaired or tested. Startup replaces resident incarnations; it
does not adopt them, and the service retains `KillMode=mixed`. Arrange an outage
with all owners, inventory desired targets and retained working sets/checkpoints,
and preserve required application data before an authorized rollout. Running
targets recover with new incarnations; paused RAM does not survive and a Paused
target becomes unsatisfied. Do not use a production restart as an isolated
sandbox test. `just sandbox-install` installs files but does not restart hostd.

Upgrade hostd and its clients together: current clients require structured status
and current-generation, exact-incarnation Ready before guest access; a legacy
host without that status is Unknown, not healthy. After an authorized deployment,
verify the running executable identity again and inspect desired execution,
operation outcomes and status conditions, not merely a successful RPC or process.
In an approved disposable environment, exercise confirmed runtime exit with a
file newer than the last checkpoint (the replacement must retain it), Paused RAM
loss (no replacement boot), live-but-unresponsive and Unknown/identity-mismatch
observations (no destructive replacement), superseded/replayed commands, and
read/attach/exec while not Ready (no implicit Start). Test daemon restart only
with approval covering **all** resident sandboxes. These are verification steps,
not a claim that this checkout has been deployed or live-tested.

## API semantics

- **IDs and names.** Sandbox and snapshot IDs are canonical lowercase UUIDs; a
  caller may choose a sandbox ID; otherwise the host generates it. Every new
  sandbox requires a caller-provided name, even with an explicit ID. Names are
  immutable and unique among live sandboxes, including reservations and those
  still being deleted (snapshot names among live snapshots), and are never
  UUID-shaped. Sandbox names match `[a-z][a-z0-9-]{0,62}`. Snapshot names allow 1–63 lowercase letters, digits,
  hyphens and dots, starting and ending with a letter or digit; empty names,
  dot-only names and path components are invalid. Snapshot names are metadata,
  never hostnames or storage paths. Every `sandbox`/`snapshot` request field takes
  either its resource's ID or name. A deleted sandbox keeps its ID
  forever (`GetSandbox` by ID returns it as `DELETED`) and frees its name only
  when deletion finishes. A name alone never adopts an existing sandbox.
  Existing unnamed records remain usable by ID and are never renamed or
  backfilled.
- **Images.** A registry reference is resolved to its manifest digest (pin
  `repo@sha256:…` to skip the registry). `docker-daemon:NAME[:TAG]`, only where
  the operator set `docker_daemon_images` (`failed_precondition` otherwise),
  takes an image from the host's Docker engine: its image ID is looked up
  through the engine's API and the image is pinned as
  `docker-daemon:sha256:<ID>`; the first use exports it through Skopeo
  (`docker save`, seconds per GB), and the resolution is remembered per ID and
  Skopeo version (and forgotten if a later export no longer matches it), so
  later reservations of the same ID cost one API call. An interrupted export's
  scratch is removed, at the latest at the next start. Other local transports are refused. The image's `USER` is
  ignored: commands run as UID 1000.
- **Desired execution and observed status.** `Sandbox.spec.execution` is the
  durable target (`RESERVED`, `RUNNING`, `PAUSED`, `SUSPENDED`, `DELETED`), not
  a liveness report. `generation` advances only when that target or suspension
  mode changes. `revision` is the independent `expected_revision` CAS epoch:
  every newly accepted command advances it, including a same-target Start that
  requests fresh verification. Status updates advance neither counter.
  `status.status_version` identifies status publications;
  `status.observed_generation` identifies the desired generation evaluated.
  `status.phase`, `observed_at`, `incarnation_id` and structured conditions report
  observations. A `Ready` condition has True/False/Unknown, reason, message,
  generation, incarnation and transition time. True requires fresh verified
  runtime ownership/liveness and a bounded `GetGuest` round-trip on that exact
  incarnation's transport with no guest hold. Desired Running, phase Running,
  or matching generations alone do not establish Ready. Legacy `state` is an
  observed-phase projection, never the desired target. Paused and Suspended may
  converge with Ready False; missing or stale status is not healthy.
- **Reserve** resolves the image, checks it (bash present; dockerd and
  iptables for a Docker sandbox), pins a source snapshot and reserves ID and
  name, without provisioning. **Create** reserves implicitly, or accepts Running
  for a reservation named by `sandbox_id`; its name, labels and creation spec
  must then be empty or equal to the reserved ones. An existing ID's
  Reserve/Create replay may omit its name and all other creation fields,
  including for a legacy unnamed reservation. A new identity cannot omit its
  name. Reserve/Create are idempotent by `sandbox_id`, with deterministic
  operation IDs; so is **Delete**.
- **Accepted is not converged.** Create, Pause, Start, Suspend and Delete commit
  their target and operation before side effects; reconciliation may still be
  pending when the RPC succeeds. `Operation.outcome` is `ACCEPTED`, `CONVERGED`,
  `FAILED` or `SUPERSEDED`, and its generation is the one originally accepted.
  Legacy operation state projects these to pending/completed/failed; superseded
  uses `aborted`. Inspect the response operation, `GetOperation` and current
  sandbox status. A converged old operation is not proof of current health.
  Temporary convergence failures remain accepted and are retried without
  restoring an earlier target. A newer accepted command explicitly supersedes
  an older pending operation; terminal operation history is immutable.
- **Pause, Start, Suspend** take `request_id` (the operation ID; generated when
  empty) and an optional `expected_revision`. Repeating the original action,
  target and expected revision returns its recorded disposition before checking
  current preconditions; another intent under that ID is `aborted`. Replay
  neither accepts a new command nor refreshes its generation. Refusals such as
  stale revision or wrong state are recorded too. A lost response or caller
  deadline does not cancel accepted intent: poll `GetOperation`, do not submit a
  new request ID merely to wait. Operation records include action, target,
  outcome/state, error code/message and resulting `Sandbox` or `Snapshot`.
- **Errors** carry the codes host.proto lists. Notably: `failed_precondition`
  for the wrong state or a referenced snapshot, `aborted` for a revision
  mismatch or a reused `request_id`, `unavailable` while busy or shutting down,
  `resource_exhausted` at `max_sandboxes` or below `minimum_free_bytes`,
  `unimplemented` for memory suspension of a gVisor sandbox and unknown
  network modes,
  `failed_precondition` for `NETWORK_MODE_FULL` on a host that does not offer
  it.
- **Limits** (`invalid_argument` beyond them): at most 64 labels, keys 1–128
  bytes (UTF-8) without whitespace, control characters or `=`, values at most
  1024 bytes without control characters; `cpu_millis` at most 1000000,
  `memory_bytes` 0 or at least 128 MiB, `pids_limit` at most 1000000; image
  references at most 1024 bytes, not starting with `-`, without
  whitespace or control characters; `docker.storage_bytes` 0 or at least 64 MiB
  and at most the memory limit.
- **Reported checkpoint.** `checkpoint_id` and its residency are set only while
  the checkpoint is selected (suspended, or recovery-required); a started
  sandbox does not run from it. `suspend_mode` says what it holds then:
  `SUSPEND_MODE_FILESYSTEM` (a start boots) or `SUSPEND_MODE_MEMORY` (a start
  resumes the processes); `Snapshot.mode` the same for a snapshot (memory
  snapshots clone warm).
- **Capabilities**: pause, filesystem suspension, snapshots, interactive exec,
  network modes `NONE` and, when enabled, `FULL`; `runtimes`
  (`RUNTIME_GVISOR`, `RUNTIME_FIRECRACKER`: the enabled ones, default first);
  memory suspension (`suspend_memory`) where Firecracker is offered, for its
  sandboxes; no archive.
- **Runtime.** A per-sandbox choice: `gvisor` is light and fast to start,
  `firecracker` a microVM with its own kernel for serious work (Kubernetes,
  kernel features, heavy builds). `SandboxSpec.runtime` unspecified means the
  host's default; an unknown value is `invalid_argument`, one the host does not
  offer `failed_precondition`. The spec keeps what was asked for,
  `Sandbox.runtime` what runs (fixed at reservation), `Snapshot.runtime` its
  source's. A firecracker snapshot starts only firecracker sandboxes.

## Networking

`NETWORK_MODE_NONE` (the default) is loopback only: `runsc --network=none` in a
fresh network namespace. Nothing below applies to it, and it costs nothing.

`NETWORK_MODE_FULL` is outbound IPv4 through NAT (`network.rs`):

- **Per incarnation**: a network namespace `/run/netns/bruh-sb-<incarnation>`
  and a veth pair. The host end, `bsbh<10 hex digits>` derived from the
  incarnation, is an isolated port (`bridge_slave isolated on`) of the bridge
  `bruh-sb0`, whose address is the subnet's first (`10.88.0.1/16`). The guest
  end is `eth0` with the incarnation's address and a default route via the
  bridge. runsc runs with `--network=sandbox` and the namespace path in the OCI
  spec, so gVisor's own network stack drives `eth0`; the host kernel only
  bridges, filters and routes. Only that `run` gets `--network=sandbox`; other
  runsc commands act on existing state.
- **Addresses** are leased in the catalog (kind `leases`, keyed by incarnation)
  before the namespace exists, lowest free first, and released when the runtime
  is deleted (suspend, delete, recovery). Startup, after recovery has stopped
  every runtime, deletes every `bruh-sb-<uuid>` namespace, `bsbh…` port of the
  bridge and lease that no running or paused incarnation owns; nothing of another
  shape is touched. A cold start or clone with `FULL` in its spec gets a new
  address. A clone takes its own spec's mode, never the snapshot source's.
- **What a FULL sandbox reaches.** Destinations routed through the host's
  **uplinks**: the interfaces it routes the internet through when the
  firewall was last asserted (the internet, and the LAN on those
  interfaces). They are the interfaces of the main table's IPv4 default
  routes (every nexthop of a multipath route; VLAN names such as `eth0.100`
  included) and those the kernel's forwarding lookup picks for a sandbox's
  traffic to `1.1.1.1` and `149.112.112.112` (`ip route get … from
  <sandbox> iif bruh-sb0`; no packet is sent), so policy routing (a
  Tailscale exit node, wg-quick, Mullvad) and a VPN's `0/1` and `128/1`
  routes count: a full-tunnel VPN is an uplink, and so is everything routed
  through it. Nothing else: no host address (the bridge's, the LAN address,
  Docker's and Tailscale's, and no port another ruleset DNATs on them, such
  as Docker's `-p`), no other local network (Docker and compose bridges and
  their containers, Tailscale peers, VPNs without the default route), no
  other sandbox, no IPv6. Nothing connects in. A host without any route to
  the internet gives FULL sandboxes no egress; hostd logs each change of the
  uplinks, and that case, to its journal.
- **Firewall** (`inet bruh_sandbox` and `bridge bruh_sandbox`, replaced
  atomically): bridge traffic to host-local addresses is dropped at
  `prerouting` (priority raw), before any DNAT, and whatever reaches `input`
  from the bridge is dropped; forwarded traffic from the bridge whose output
  is not an uplink is dropped, as are IPv6 and source addresses outside the
  subnet; connections into the bridge, forwarded or host-originated, are
  dropped except replies; egress through the uplinks is masqueraded. Every
  nftables base chain runs, so a `DROP` policy elsewhere (Docker's and
  Tailscale's iptables `FORWARD`) would still drop the egress: hostd accepts
  exactly bridge-to-uplink traffic and its replies in the iptables `filter`
  chain `BRUH-SANDBOX-FORWARD`, jumped to first from `FORWARD` (written with
  `iptables-restore --noflush`; iptables-nft owns that table), and nothing
  else, so Docker's own chains (`DOCKER-USER`, `DOCKER-FORWARD`) still decide
  everything that concerns Docker. The firewall is written at startup and
  checked every 30 s and before every FULL launch (listings and uplinks
  compared with the last write; rewritten when either differs). A check, an
  attach and a detach never interleave their writes, so a rewrite never drops
  a port pinned meanwhile. Nothing of another table is changed or removed.
- **Layer 2.** Each port is pinned to its sandbox: the guest's `eth0` gets a MAC
  derived from the incarnation; the port has MAC learning and unknown-unicast
  and multicast flooding off, a static FDB entry and a permanent neighbour
  entry for that MAC and the leased address, and the bridge-family table drops
  every frame from a port that is not IPv4 or ARP carrying exactly that MAC and
  address (Ethernet source, IP source, ARP sender MAC and IP). Ports are
  isolated from each other. So even a Docker sandbox, which may craft raw
  frames, cannot take another sandbox's MAC or address or receive its replies.
- **DNS**: `network.dns`, else the IPv4 upstreams of
  `/run/systemd/resolve/resolv.conf` (never the 127.0.0.53 stub), else
  `/etc/resolv.conf`, keeping only servers the sandbox reaches: the forwarding
  lookup from its address must leave through an uplink. A resolver on a host
  address (dnsmasq on the LAN IP) or behind another interface (a split VPN's,
  Tailscale's 100.100.100.100) is skipped, since the firewall drops it and
  every lookup would wait for it to time out; with none left, a FULL launch
  fails with `failed_precondition` naming the skipped servers and
  `network.dns`, which the operator then points at resolvers reachable
  through the uplinks. No firewall exception is made for DNS. Written to a
  root-owned `resolv.conf` in the incarnation's
  bundle and bind-mounted read-only at `/etc/resolv.conf`, so it never reaches
  the working set or a checkpoint (an image without `/etc/resolv.conf` gets an
  empty mount-point file there).
- **Host requirements**: iproute2 (`/usr/bin/ip`, `/usr/bin/bridge`), nftables, iptables-nft and
  `net.ipv4.ip_forward=1`. hostd sets `ip_forward` if it is 0 and logs that this
  is a host-wide change. It refuses to start if the subnet overlaps an address
  on another link or `network.bridge` names a non-bridge.

Limitations: a flushed ruleset or moved default route takes effect for running
FULL sandboxes within 30 s. No IPv6, no inbound connections or port forwards
(port forwarding is client-side, over `GuestService.Connect`).

## Guest connections and the proxy

hostd keeps one HTTP/2 connection per running incarnation, over the stdio of
`runsc exec … /opt/bruh/bruh-sandbox-guestd connect /run/bruh/guest.sock` (a
byte pipe into the guest socket). It is opened on first use; the controller
probes it before publishing Ready, and every call multiplexes on it. A dead
bridge may reconnect only to that same incarnation. Pausing, stopping or
replacement fences existing I/O and cached clients; a later incarnation never
reuses one. Guest connection failures are bounded, incarnation-owned hints for
reconciliation, not evidence that a runtime exited. Its HTTP/2 keepalive (pings every 10 s) allows
150 s for an answer: a live snapshot freezes the guest with the connection
open, and the freeze's runsc commands are bounded at 90 s in all (six
15-second command timeouts), plus a minute's allowance for the Btrfs snapshot
(one ioctl, not interruptible, usually well under a second). A bridge
whose `runsc exec` dies closes its pipes and fails at once.

A `GuestService` call on the host socket carrying `bruh-sandbox-id: ID|name` is
admitted against that sandbox and forwarded: `Exec` in both directions with
half-close (closes stdin) and cancellation (kills the process group), `Run`,
`ReadFile`, `WriteFile` (a broken caller stream cancels the write rather than
committing it), `MakeDirectory`, `GetGuest`, and `Connect` (a TCP connection
from inside the sandbox, both ways with half-close; port forwarding). The caller's deadline is
propagated. Refusals: `not_found` for an unknown sandbox, `failed_precondition`
when it is not current-generation Ready or while a lifecycle operation fences
it (host.proto's "wrong state, fenced"), `resource_exhausted` beyond 256 concurrent calls. `Hold` and `Release` are
`permission_denied`: the host owns that fence. Admission never takes the host's
authority lock. A caller stream that breaks (an oversized or malformed
message) fails the call with its error and cancels it at the guest. hostd pings
its clients over HTTP/2 (every 10 s, 20 s timeout), so a client that vanished
behind `ssh://` loses its calls and no longer blocks pause and suspend.

A short catalog authority section accepts commands and publishes status; it
never spans runtime/storage work or guest/network awaits. A bounded,
per-sandbox-serialized controller reloads durable intent on each pass, retries
failures and periodically resyncs even if runtime-exit or guest-failure hints are
lost. A client reset or deadline does not cancel accepted work; it finds the
outcome with `GetOperation`. Guest reads, connect/attach, exec, file access and
status inspection never change desired execution or implicitly Start a sandbox.
Host-internal readiness probes and Hold/Release can use the exact incarnation
while public admission is closed.

## Lifecycle

| State | Meaning |
|---|---|
| `RESERVED` | reserved, nothing provisioned |
| `CREATING` | provisioning |
| `RUNNING` | runtime observed running; guest calls additionally require current-generation Ready |
| `PAUSED` | runtime frozen behind a durable admission fence; RAM retained |
| `SUSPENDED` | no runtime; a sealed local filesystem or memory checkpoint is selected |
| `RECOVERY_REQUIRED` | reconciliation cannot establish a safe runtime/storage state; fenced and inspectable |
| `UNKNOWN` | runtime ownership/liveness is uncertain; not permission to replace it |
| `UNSATISFIED` | desired execution cannot currently be met, such as Paused after RAM loss |
| `DELETING`, `DELETED` | teardown; a permanent tombstone |

- Pause and suspend close admission, wait up to 2 s for proxied calls to end,
  then `Hold` the guest with the operation's UUID, which succeeds only once every
  guest call has finished its cleanup. Genuine busy/held state is distinguished
  from a failed transport using bounded guest/runtime observation. A busy or
  unreachable but possibly live guest is not forcibly replaced: the accepted
  target remains pending and fenced for retry, with its diagnostic in status.
- Filesystem suspend from `PAUSED` thaws behind the retained fence so init can
  shut down. It is a cold stop: processes do not survive `start`. Memory
  suspension, where offered, instead preserves a matching disk/RAM checkpoint.
  A confirmed-dead runtime needs no Hold; its retained files are sealed
  crash-consistently, not described as a clean guest shutdown.
- Start thaws a paused runtime (resume, then `Release`), restores the selected
  suspended checkpoint, or cold-boots the retained current working set after
  confirmed runtime loss. It always verifies the guest before Ready. An absent
  Paused target is unsatisfied: no boot-and-pause can recreate its lost RAM.
- While execution remains desired Running, a confirmed exit/absence triggers
  automatic replacement after exact-identity teardown proves the old writer is
  gone. The current writable working set wins over any older checkpoint; a lost
  working set is a recovery failure, never permission for an empty replacement.
  No daemon restart or manual suspend/start cycle is required for an ordinary
  exited Running incarnation. Unknown, identity mismatch and live-but-unresponsive
  observations block destructive recovery and are retried safely.
- Suspension also clones the new checkpoint into a fresh working set ahead of
  time, so a cold start does not pay for a Btrfs snapshot. The clone shares all
  extents with the checkpoint until written.
- `CreateSnapshot` names a suspended sandbox's current storage generation, or captures
  a running or paused one live (below). Reservations pin their source
  snapshot, so `DeleteSnapshot` refuses while any sandbox or reservation
  references it.

### Live snapshots

`CreateSnapshot` on a running sandbox: run `sync` in the guest through its
connection (bounded, 30 s), freeze the runtime (`runsc pause`), take a
read-only snapshot of the working set, thaw (`runsc resume`), and record the
snapshot as a new storage generation like a suspended sandbox's (clones work the
same way). Desired generation, revision, state and admission are unchanged; proxied calls keep running
and stall only for the freeze. A paused sandbox is snapshotted without thawing
(its guest drained before it froze). The snapshot holds every write that
completed before the call; concurrent writes are in or out as after a crash.
Memory, processes and ephemeral mounts (`/tmp`, `/run`, and an explicitly
RAM-backed Docker store) are not captured. The default disk-backed Docker store
is included as crash-consistent files, not nested process continuation. Docker
may recover or restart containers according to its own policy on a cold start;
clones never share writable engine state. The new generation stays pending until the snapshot record pins it; a crash or a
failed catalog write in between leaves it to the startup sweep, which deletes
it. The runtime is thawed on every path: a `runsc pause` that fails may have
frozen it anyway, so hostd then resumes it if `runsc state` reports it
paused; a thaw that fails leaves the sandbox `RECOVERY_REQUIRED`.

The guarantee and how it is met, measured: with gVisor's default
(`--file-access=exclusive`) rootfs, `write(2)` and shared-mapping writes
reached the host file immediately (checked by freezing a writer that never
syncs and reading the working set on the host); the guest `sync` is kept as
the explicit flush gVisor's caches may need. `--file-access=shared` was
rejected: it does not change write visibility and costs every file operation.
Cost (debian:12 and bruh-sandbox:dev, a `cargo build --release` of ripgrep
running):

| | Time |
|---|---|
| freeze (pause + snapshot + resume) | 48–79 ms |
| guest `sync`, idle / small writer / during the build | 17 ms / 156 ms / up to 1.6 s |
| release build with five live snapshots / without | 12.4 s / 14.0 s (noise) |

### Durability

Desired execution, the accepted operation and supersession of an older pending
operation are committed together in a FULL-synchronous SQLite transaction before
runtime/storage side effects. Planned incarnation, working-set and checkpoint
identities are saved before their creation or teardown, so a later pass can
reconcile interrupted work without losing the latest writable files. Status
publication does not consume a command revision or desired generation. A
superseded worker may preserve owned-resource progress but cannot settle or
replace newer intent. Delete remains a durable Deleted target until teardown
succeeds; retries/startup continue it without another Delete request and retain
all owned identities until cleanup is proven complete.

**Service restart or stop ends resident execution.** Startup is explicitly
replacement, not live adoption: before serving, hostd closes admission and tears
down recorded/planned incarnations by identity, retaining current working sets
and durable desired targets. The existing `KillMode=mixed` service policy is
unchanged. Reconciliation re-establishes Running with a fresh incarnation from
those files, continues interrupted suspension/deletion, and reports Paused with
lost RAM as unsatisfied rather than inventing process continuity. A restart is a
host-wide disruption, not the normal remedy for one exited Running sandbox.

Current-profile legacy records without a desired target are migrated once from
recorded lifecycle intent, falling back to their observed phase; generation is
initialized from the old revision, then the counters diverge as described above.
A legacy `RECOVERY_REQUIRED` record without an actionable pending intent is
conservatively treated as Suspended, not assumed Running. Persisted operation
intents and terminal dispositions keep their original replay shape across the
upgrade; retry safety does not depend on refreshing them to today's status.
This record migration does not make schema-1/schema-2 or OverlayFS catalogs
supported.

### Safety properties

Image traversal is descriptor-relative with `O_NOFOLLOW` (a guest symlink never
becomes a host path); runtime bundles, cgroups and subvolumes are identity-checked
(inode, Btrfs UUID, read-only state, no nested subvolumes) before anything is
signalled or deleted;
the catalog refuses symlinked, hard-linked or loosely permissioned files; the
guest asset is a verified static ELF sealed by digest.

hostd is a child subreaper: runsc's detached processes become its children.
Teardown kills an incarnation's cgroup and reaps exactly the processes it
captured from it as pidfds, never with `waitpid(-1)`, which would take the
exit status of hostd's own commands. gVisor's fd-parking helper
(`runsc-fd-parking`), which `runsc run` starts in hostd's cgroup rather than
the sandbox's, is claimed as a pidfd right after `runsc run`: found by name
among the processes of hostd's own cgroup (after a failed launch, among all
processes started since, as one that already exited has left its cgroup),
unless it holds a pidfd of another incarnation's process. Teardown gives it
the kill timeout to exit after its sentry, kills it otherwise, and reaps it,
so a launch leaves no zombie behind.

## Latency

RFC 0025 measurements on the development workstation (release builds,
loop-backed Btrfs pool, load average ~16), median of 9, before this interface:

| Phase | Time |
|---|---|
| reserve, digest-pinned image already cached | 13 ms |
| reserve, image tag | ~2.2 s (registry round trips) |
| create → guest ready | 57 ms |
| start from filesystem-suspended + first command | 99 ms |
| clone from snapshot: reserve + create + first command | 114 ms |
| pause / thaw + command | 21 / 28 ms |

Current figures, profile `btrfs-snapshot-v1` (`tests/live.rs`
`latency_medians`, client-side, digest-pinned debian:12, median of 7):

| Phase | Time |
|---|---|
| create, `NONE` | 95 ms (56–80 ms inside hostd: working set 19 ms, runsc 55 ms) |
| create, `FULL` | 106 ms (network setup ~17 ms) |
| create, Docker engine (bruh-sandbox-dind:dev) | 1.4 s (dockerd start) |
| start from filesystem-suspended + first command | 103 ms |
| clone from snapshot + first command | 122 ms |
| command (proxied `Run`) | 6 ms |
| storage alone: create working set / checkpoint / clone | 11–12 ms each |

Commands no longer start a `runsc exec` each: they multiplex on the
incarnation's connection. Pin images by digest (`repo@sha256:…`) to skip the registry. `runsc
run` (gVisor boot) is ~45 ms of every launch. Readiness is a pipe passed to the
guest (`runsc --pass-fd`, `init --ready-fd 3`): `serve` writes one byte once its
socket listens. Set `BRUH_RUNSC_TIMING=1` in hostd's environment to log
per-phase timings to its journal.

## Docker inside a sandbox

`docker.enabled` in the host config (it requires `network.full`) offers
`SandboxSpec.docker`; `GetHost` reports `capabilities.docker`. A Docker spec
needs `NETWORK_MODE_FULL` (`invalid_argument` otherwise; `failed_precondition`
on a host without Docker) and an image with dockerd and iptables (checked at
reserve). The host config is checked again before every launch (creating a
reservation, a cold start), as `NETWORK_MODE_FULL` is: once the operator
turns `docker.enabled` off, no Docker sandbox launches (`failed_precondition`,
also for a repeated `ReserveSandbox`) until it is turned on again; suspend and
delete still work. Such a sandbox
differs only in its runtime profile:

- init runs as root inside gVisor with gVisor's Docker capability set
  (`AUDIT_WRITE CHOWN DAC_OVERRIDE FOWNER FSETID KILL MKNOD NET_ADMIN
  NET_BIND_SERVICE NET_RAW SETFCAP SETGID SETPCAP SETUID SYS_ADMIN SYS_CHROOT
  SYS_PTRACE`), as `init --ready-fd 3 --docker` (with `--docker-storage BYTES`
  only for an explicitly RAM-backed store); guestd prepares the store, sets up
  forwarding and SNAT, starts dockerd
  (`--iptables=false`) and runs `serve` as UID 1000 in the socket's group, with
  `DOCKER_HOST` set. Readiness waits for the engine (hostd allows 90 s).
- runsc runs it with `--net-raw` and `--allow-packet-socket-write`. The spec
  mounts gVisor's own emulated cgroup hierarchies (v1) at `/sys/fs/cgroup` and
  a tmpfs at `/run`, so dockerd's pid files and sockets never reach a snapshot.
  Not cgroup v2: on v2, nested runc enforces device rules with a
  `BPF_CGROUP_DEVICE` program, which gVisor does not implement, so every
  non-privileged nested container fails to start (verified live). Outer host
  cgroup-v2 CPU/memory/PID limits remain authoritative: gVisor reports nested
  usage but does not enforce nested CPU/memory limits.
- `docker.storage_bytes: 0` (the default) leaves `/var/lib/docker` on the
  sandbox's Btrfs-backed root filesystem. The pinned gVisor overlay filesystem
  supports a gofer-backed upper, so the engine can use overlay2 without keeping
  its image store in RAM. Data persists across cold starts and is included in
  filesystem snapshots; nested running processes are not restored. Disk usage
  shares host capacity, with no per-sandbox quota; `minimum_free_bytes` only
  gates new reservations. Nonzero explicitly selects a tmpfs of that many
  bytes (at least 64 MiB, no more than sandbox RAM), excluded from snapshots
  and empty on cold start. Existing running incarnations are unchanged; a
  cold start with zero now selects disk rather than the old half-RAM default.
- Embedded Docker DNS requires legacy iptables. The daemon gets a private
  root-owned PATH selecting `iptables-legacy` (and `ip6tables-legacy` when
  available); a generic binary is accepted only if it reports `(legacy)`.
  nft-only images fail with an actionable error. Keep `--iptables=false` and
  manual source NAT: Moby's full firewall setup needs the unsupported legacy
  `addrtype` match. Do not enable the runtime's experimental nftables flag.

`/tmp` is a mode-1777 disk-backed directory owned by each runtime incarnation,
bind-mounted from its private bundle. It has no arbitrary 256 MiB RAM ceiling,
is excluded from filesystem snapshots, and is discarded when that incarnation
is deleted. `/var/tmp` stays on the root filesystem and therefore persists and
is snapshotted; the development image sets `TMPDIR=/var/tmp` for build tools.
Neither path has an independent disk quota. These changes do not alter an
already running incarnation.

Docker compatibility is not Kubernetes compatibility. On `release-20261026.0`,
stock k3s 1.35 and 1.37 kubelets cannot start because required kernel/vm/key
sysctls are absent or read-only, and nested CPU/memory controls do not enforce
limits. Source inspection of `release-20261102.0` found the same mandatory
sysctl gaps; a runtime pin bump or cgroup-v2 presentation does not fix them.
See the [proc sysctl map](https://github.com/google/gvisor/blob/release-20261026.0/pkg/sentry/fsimpl/proc/tasks_sys.go)
and [kubelet's mandatory validation](https://github.com/kubernetes/kubernetes/blob/v1.37.2/pkg/kubelet/cm/container_manager_linux.go).
Full local Kubernetes needs a verified real-Linux-kernel backend. Privileged
Docker shares the host's kernel and powerful device/capability access: use it
only for trusted workloads, preferably on a dedicated Linux VM/machine. A
separate Docker context on the same host is not isolation, and runsc's KVM
platform still uses the emulated Sentry kernel, not a Linux guest kernel.
There is no silent privileged fallback. API-only `--disable-agent` is not a
working local cluster. A compatibility check must demonstrate a Ready node,
successful scheduled pod and actual in-cluster DNS queries; a running daemon
or CoreDNS pod alone proves none of those.

Verified with `docker-daemon:bruh-sandbox-dind:dev` (Docker 26.1.5):
`docker run hello-world`, `docker build`, nested containers reaching the
internet, and `-p 8080:80` reachable at `127.0.0.1:8080` inside the sandbox
(published through docker-proxy, which works with `--iptables=false`) and,
through `GuestService.Connect`, from the host with `bruh sandbox port-forward`.

## Firecracker runtime

The normal topology is **bruh → hostd on the workstation → one on-demand
Firecracker microVM per sandbox**. There is no permanent outer VM and no
Kubernetes dependency. A sandbox used to test the installation is just an
ordinary sandbox: agents can create independent ones, and deleting the test
sandbox does not remove the host's ability to create more.

### Agent setup and reusable bases

Install hostd and the Firecracker assets described below once, then configure a
`sandbox_host` provider **on the computer running the agent**. A laptop's config
is separate from the workstation's. See the [provider registration
example](../compute-sandbox/README.md#registering-firecracker-for-agents); an
installed host alone does not register a provider. After setup, a user can ask:

> Create a Firecracker sandbox, install the OS packages needed for this project,
> and save a reusable base snapshot. Work in a separate clone of that base.

The standard development image (`bruh-sandbox:dev`) includes passwordless
`sudo` for the `sandbox` user. Guest root is inside the VM, not on the host. No
special create flag is required. Install packages with `sudo apt-get`; existing
sandboxes and snapshots retain their old image until explicitly updated.
Custom images need their own sudo package and policy.

For example, on a host configured to import its local Docker images and provide
FULL networking (build the development image with `just sandbox-image` first):

```sh
bruh sandbox create --name base-builder --runtime firecracker \
  --image docker-daemon:bruh-sandbox:dev --network full --cpu 2000 --memory 2G
bruh sandbox exec base-builder --shell 'sudo apt-get update && sudo apt-get install -y jq'
bruh sandbox snapshot create base-builder dev-base-v1
bruh sandbox create --name task-one --runtime firecracker \
  --from-snapshot dev-base-v1 --network full --cpu 2000 --memory 2G
```

Finish package installs and quiesce application writers before taking the base
snapshot. Filesystem snapshots preserve installed OS packages, configuration and
on-disk data. Each clone has independent writable state; it cannot modify the
base or another clone. Do not bake credentials into a shared base. Prefer
provider-managed snapshots for agent workflows; a direct CLI snapshot is not
automatically registered in a provider's inventory.

Docker can be installed like any other guest software, then included in a base
snapshot. A filesystem snapshot does **not** preserve running processes. Guest
PID 1 is guestd, not systemd: package installation or `systemctl enable` does not
arrange service startup on later boots. To have guestd start and supervise
Docker automatically on every cold boot, create from an image/snapshot containing
`dockerd`, the Docker client and `iptables`, with `--network full --docker`.
The agent can also start its own daemons explicitly. Omit `--docker-storage` to
keep Docker images and volumes on the snapshotted root disk. Memory snapshots
can resume processes instead; see the lifecycle section below for compatibility
and connection limits.

### Host configuration

Sandboxes with a real Linux kernel ([RFC 0027](../../docs/rfcs/0027-firecracker-runtime.md)):
full netfilter and real cgroups, including the kernel facilities Kubernetes
needs. A custom Linux 6.1 guest reached K3s node Ready, but scheduled pods,
Service traffic and in-cluster DNS have not passed end-to-end verification;
Kubernetes compatibility is not yet established. A second implementation of
`backend.rs`'s `RuntimeOps` (`firecracker.rs`), behind the same API,
lifecycle, storage profile, FULL networking and `GuestService`. A host config
with a `firecracker` object offers it; `runtime` (`"gvisor"`, alias `"runsc"`,
or `"firecracker"`) picks the host default and `SandboxSpec.runtime`
(`RUNTIME_GVISOR`, `RUNTIME_FIRECRACKER`; `bruh sandbox create --runtime
firecracker`) a sandbox's.
`HostCapabilities.runtimes` lists the offered runtimes, default first; the
record keeps the effective one, so every later launch, pause and teardown of a
sandbox goes to the runtime that created it (a runtime turned off since then
refuses its launches with `failed_precondition`, like FULL and Docker).

```json
"firecracker": {
  "firecracker": "/usr/local/bin/firecracker",
  "jailer": "/usr/local/bin/jailer",
  "kernel": "/usr/local/share/bruh-sandbox/vmlinux",
  "boot_args": "",
  "mkfs_ext4": "/usr/sbin/mkfs.ext4",
  "uid": 61000,
  "gid": 61000,
  "disk_bytes": 34359738368,
  "memory_overhead_bytes": 134217728,
  "writeback": false,
  "balloon": false
}
```

Every field is optional (these are the defaults). `uid`/`gid` are the jailed
VMM's: give them to nothing else. `boot_args` are appended to hostd's kernel
arguments (`console=ttyS0 reboot=k panic=1 pci=off i8042.noaux i8042.nomux
i8042.dumbkbd random.trust_cpu=on quiet loglevel=4`).

**Host requirements**: Linux with usable `/dev/kvm` on the workstation. Nested
virtualization is needed only if the operator deliberately runs hostd inside
another VM. Install
Firecracker and its jailer, the same `v1.x` release, root-owned (checked at
startup and by `GetHost{check}`); e2fsprogs 1.43 or later. The kernel is an
uncompressed x86_64 `vmlinux` with everything built in (the guest has no
modules): virtio-mmio block, net and vsock (`VIRTIO_VSOCKETS`), ext4,
devtmpfs, tmpfs, cgroup v2, `BLK_DEV_INITRD`, the 8250 serial console, and
i8042 with `KEYBOARD_ATKBD` (the Ctrl-Alt-Del fallback). Kubernetes needs more:
overlayfs, bridge, veth, vxlan, netfilter (nf_tables and the iptables
`nat`/`filter` tables, conntrack, `br_netfilter`, the usual `xt_*` matches),
namespaces and seccomp. Firecracker's CI kernels boot, but are not built for
Kubernetes.

**Storage: Btrfs does the work.** Firecracker has virtio-blk and no
virtio-fs, so the root filesystem is an ext4 image, `bundle/disk.ext4`, in the
working set beside `bundle/rootfs`. Nothing on a hot path is O(data):

- **Once per image base, ahead of time** (at the first reservation of the
  image for Firecracker): hostd takes a writable snapshot of the image's
  read-only base, prepares `bundle/rootfs` as runsc would (`/workspace`, the
  home, mount points), builds a sparse `disk_bytes` image from it with
  `mkfs.ext4 -d` (no mount, no loop device; inode tables and journal stay
  holes; `-O ^orphan_file` for pre-5.15 kernels), and seals the result as a
  read-only subvolume, the **Firecracker base** (catalog kind
  `firecracker_bases`, keyed by the base's Btrfs UUID). A build interrupted by
  a crash leaves an unreferenced working set and checkpoint the startup sweep
  deletes.
- **Create** is a writable snapshot of the Firecracker base (O(1)): every
  sandbox from an image shares all of the image's extents. The image is
  `chown`ed to the jail UID at launch (metadata only). **Suspend, snapshot,
  clone, cold start** are the profile's unchanged subvolume snapshots: O(1),
  copy-on-write per 4 KiB block (the ext4 block size). Images are never
  `nodatacow`, which would stop snapshots from sharing them. Any copy of a
  file is a reflink (`FICLONE`), never bytes.
- **Per-sandbox capacity**: `Resources.disk_bytes` (`bruh sandbox create --disk
  128G`, or `compute.create({disk_bytes: 137438953472})`) selects the Firecracker
  root disk's virtual capacity. Explicit sizes require the host's `disk_size`
  capability and runtime Firecracker; gVisor does not enforce a root disk quota
  and rejects the option. Values are at least 1 GiB, 4 KiB aligned, and fit a
  signed 64-bit count. Omission for a new image uses `firecracker.disk_bytes`
  (32 GiB by default); this host setting is a default, not a per-VM ceiling.
  Reservation freezes the resolved capacity and reports it in effective
  resources. A later host-default change never resizes that reservation.
  Derived image bases are sized/cache-keyed appropriately so one requested size
  does not impose its disk capacity on an unrelated new sandbox.
- **Snapshots and growth**: filesystem clones inherit the source capacity when
  omitted and may explicitly choose a larger capacity, never a smaller one.
  Memory clones/restores preserve the saved device capacity exactly. Legacy
  snapshots/records without capacity metadata use the existing disk's actual
  size, not a new host default; memory restore must never extend its backing
  file. Cold boot extends a smaller image sparsely to the frozen capacity, and
  guestd grows the mounted filesystem online at boot (`EXT4_IOC_RESIZE_FS` to
  the device size; a no-op when equal). There is no live-resize API in this
  change. Sparse capacity costs host storage as data is written, not all at
  creation; it neither reserves that space nor removes the host free-space
  safeguard.
- **Reclaim**: the drive has `discard` enabled; the guest trims its root
  (`FITRIM`) every ten minutes and before it powers off, so Firecracker
  punches holes in the image and Btrfs frees the blocks no snapshot shares.
- **Consistency**: a live snapshot freezes the guest's root filesystem
  (below), so it is clean, not just crash-consistent; a normal live suspension
  stops the guest cleanly before its checkpoint. Suspending a confirmed-dead
  incarnation instead seals its retained files crash-consistently. A paused sandbox (vCPUs stopped after a
  drained `Hold`) is snapshotted as it stands: crash-consistent. Creating a
  Btrfs snapshot writes the subvolume's dirty pages back first, so a snapshot
  holds everything the guest flushed whether or not the host synced it.
- **Durability**: by default the drive is Firecracker's `cache_type: Unsafe`:
  a guest `fsync` reaches the host's page cache, not its disk. A host crash
  (power loss) can lose writes the guest considered durable and leave the
  image needing `fsck`, as for a running sandbox's working set anyway. Startup
  replaces resident execution and reconciles the retained working set toward
  its durable target; recovery does not make guest-acknowledged writes durable.
  Completed checkpoints rely on Btrfs snapshot writeback and hostd's durable
  publication, not on guest `fsync`. An interrupted checkpoint operation is
  not a durability guarantee, and snapshot consistency does not make the
  running working set's guest-acknowledged writes power-loss-safe.
  `writeback: true` (`cache_type: Writeback`) makes every guest flush an
  `fsync` of the image instead, at a cost on every flush: measured, it
  tripled a live snapshot's freeze.
- **Conversion is one way.** A generation records its runtime; reserving a
  gVisor sandbox from a Firecracker one fails with `failed_precondition` (a
  gVisor launch of a working set with an image is refused too). A gVisor
  generation starts under Firecracker (an upgrade): that working set has no
  image yet, and its first launch builds one from its tree, the only
  O(data) launch.

The directory `bundle/rootfs` of a Firecracker working set is a stale copy of
the image's base (sharing its extents, costing nothing) and the source of the
workload's `HOME`/`USER`, as under runsc.

**Boot.** hostd seals the kernel (`firecracker/kernels/<sha256>.vmlinux`) and
an initramfs built from the sealed guest daemon (`firecracker/initrd/<asset>.cpio`:
`/init` and `/dev/console`) at startup. A second, read-only drive
(`config.img`) carries `BRUH-BOOT-V1\n` and a JSON `BootConfig`
(`bruh_sandbox_api::vm`: hostname, environment, address, DNS, Docker, ports);
the kernel command line is too short for an image's environment. In the
guest, `/init` (guestd as PID 1) mounts the drive without the magic (ext4) at
`/newroot`, copies itself to a read-only tmpfs at `/opt/bruh`, moves the root
there and re-executes as `bruh-sandbox-guestd vm-boot`, which mounts `/proc`,
`/sys`, cgroup2 (`nsdelegate`), devtmpfs, `/dev/pts`, `/dev/shm` and tmpfs at
`/run`, `/run/bruh` and `/tmp` (so none of them reaches a checkpoint; `/tmp`
costs guest RAM rather than disk here), makes `/` shared, sets the hostname
(`bruh-<incarnation>`), `lo`, and for FULL `eth0`'s address and default route
(ioctls), and read-only `/etc/hosts` and `/etc/resolv.conf` binds from `/run`
(an image's symlink at a mount point is replaced by an empty file). The hosts
file retains the image's non-loopback entries and resolves the current hostname
on `127.0.1.1`. It sets `RLIMIT_NOFILE` to 2^20 and runs
the same supervisor as under runsc (`init`, Docker included): `serve` listens on
vsock port 1024 and runs every command as UID 1000. The guest kernel is the
isolation boundary: setuid binaries in the image (`sudo`) work, and guest root
is not host root. When init's children end it stops every process, syncs,
remounts `/` read-only and reboots, which ends Firecracker (`reboot=k`).

**Lifecycle.**

| hostd | Firecracker |
|---|---|
| launch | write the jail; listen on the jail's `run/v.sock_1026`; the jailer starts Firecracker with `--config-file`; ready when the guest connects to host port 1026 and writes `R` (`serve` signals init once it listens, and with Docker once the engine answers; init relays it; 60 s, 120 s with Docker); no polling |
| pause, thaw | API `PATCH /vm` `Paused`/`Resumed`: vCPUs stop, RAM stays |
| live snapshot | control port `freeze` (guest `sync` + `FIFREEZE` of `/`), `Paused`, Btrfs snapshot, `Resumed`, `thaw` (`FITHAW`) |
| stop (suspend, delete) | control port `shutdown` (init stops everything, trims, syncs, remounts `/` read-only, reboots); else `SendCtrlAltDel`; after 15 s `cgroup.kill` |
| suspend with `SUSPEND_MODE_MEMORY` | `Hold`, `Paused`, `PUT /snapshot/create` (sparse diff) into the working set, `cgroup.kill`, checkpoint: disk, VM state and memory in one subvolume snapshot |
| start of a memory checkpoint, clone of one | O(1) clone; the jailer starts Firecracker without a config; `PUT /snapshot/load` (memory file mapped privately, read lazily) with the new tap and vsock socket, resumed; control port `reconfigure` (hostname, MAC, address, routes, DNS for the new incarnation); `Release` |
| delete | stop, then remove the bundle, jail included |

The **control port** (vsock 1025, init's, not `GuestService`) takes one
line per connection: `shutdown`; `freeze`, answered `frozen` once the root
filesystem is synced and frozen, and held until `thaw` (answered `thawed`),
the connection closing, or 10 s, whichever comes first, so the guest thaws on
every path; `reconfigure <json>` (a `BootConfig`), answered `ok`; and
`memory-stats <nonce>`, answered with one JSON line containing the same nonce,
`total_bytes`, `available_bytes`, and cumulative `major_faults`. The nonce is
32 lowercase hexadecimal characters. guestd reads `/proc/meminfo` and
`/proc/vmstat` after receiving it; the host measures age from its own monotonic
request-start time, never the guest clock or the response arrival time.

**Memory snapshots.** `SUSPEND_MODE_MEMORY` (Firecracker sandboxes only;
gVisor ones refuse it with `unimplemented`) saves Firecracker's VM state
(`vmstate`) and the guest's memory (`mem`) into `bundle/vm/` of the working
set, which is bind-mounted into the jail at `/state`, while the VM is paused,
then kills the VMM and checkpoints the working set: disk and memory are one
Btrfs snapshot, so they match. Every VM runs with dirty-page tracking, and
the save is a **diff**: a booted VM's is exactly the pages written since boot
(a sparse file the size of its RAM, allocated only where the guest wrote);
a restored VM's diff is merged onto the memory it was restored from by
reflinks alone (`FICLONE` of the old file, then `FICLONERANGE` of each data
range of the diff: no byte is copied, and the result shares its extents with
both). Memory is stored raw: no compression, so snapshots and reflinks share
it block for block (mount-level Btrfs compression is the operator's choice).
Starting it, or cloning a snapshot of it, is a subvolume snapshot and a
restore whose memory file Firecracker maps privately and faults in on demand:
processes continue, nothing is copied, and clones share every unchanged page
on disk. The guest is then told its new identity over the control port
(hostname, hosts file, MAC, address, routes, DNS, and the wall clock, which
stopped while it was saved). Hosts and DNS files are rewritten in place behind
their read-only bind mounts; the hosts file is regenerated from the saved image
baseline, not the source incarnation's generated identity. The kernel reseeds
its RNG from Firecracker's VM generation
ID; vsock connections were reset, so hostd reconnects; TCP connections to the
outside do not survive. A sandbox created from a memory snapshot takes its
source's resources (unspecified ones are adopted, different ones refused with
`failed_precondition`), network mode and Docker engine. A cold start from a
memory checkpoint is not offered: the memory is the state. A booted
incarnation removes any `vm/` files its working set inherited, so a `mem`
present at the next save is always the restored VM's own backing.

Development measurements (not a latency guarantee): a warm process-preserving
clone took about 190 ms, followed by a first command in about 49 ms; a snapshot
of an already suspended sandbox took 12–18 ms. Live-freeze alone took 67–125 ms;
total live snapshot latency has not been demonstrated below 100 ms.

Recovery after a restart is as for runsc: the incarnation's cgroup is killed
and its bundle removed by identity (`identity.json`, `bruh-vm-<id>`); no host
mount, process or tap survives it. Current writable disk state is retained for
Running replacement, while a Paused target cannot recover lost RAM. Unknown
ownership or an identity mismatch blocks teardown rather than authorizing it.

**Isolation.** Per incarnation, a private bundle
`firecracker/vms/<incarnation>/` holds `identity.json`, `console.log` (the
serial console, Firecracker's and the jailer's output: the first MiB) and the
jail `jail/firecracker/<incarnation>/root/`: `vm.json`, `config.img`, `run/`
(the jail UID's: the API socket and vsock's socket) and the jailer's own
files (its copy of Firecracker, device nodes, the PID file). The root disk,
kernel and initramfs are bind-mounted into the jail in a private mount
namespace the jailer's process enters before it runs, so no host mount
exists to leak. The jailer chroots, enters new mount and PID namespaces and
drops to `uid`/`gid`; Firecracker applies its default seccomp filters. hostd
creates the incarnation's cgroup `bruh-vm-<incarnation>` beside runsc's, with
`cpu.max` (`cpu_millis`), `cpu.weight` derived from the CPU request,
`memory.max` (`memory_bytes` plus `memory_overhead_bytes`), `memory.low`
(the memory request plus that same VMM allowance), `memory.swap.max=0`,
`memory.oom.group=1` and `pids.max=256` (the VMM's threads). Omitted requests
use their corresponding limits. There is no per-VM `memory.high`: a request
is a protected baseline, not an extra throttle. The jailer joins the cgroup
before anything runs; vCPUs are `ceil(cpu_millis/1000)` (at most 32), throttled
by `cpu.max`, and guest RAM is `memory_bytes`. `pids_limit` does not reach guest processes,
which are not host processes. When the aggregate sandbox pool is enabled,
these cgroups live under the delegated parent's `pool/`, separate from the
manager. Recovery recognizes both old direct children and pooled children by
their recorded identity; toggling the pool never migrates a resident VM and
ambiguous duplicate cgroups are refused.

Guest RAM is demand-backed, but a guest's cache can retain touched pages.
`memory.low` protects against host reclaim; it does not allocate RAM or reclaim
guest cache. With `firecracker.balloon: true`, new cold boots include a virtio
balloon, initially empty, with `deflate_on_oom` enabled and one-second statistics
polling. The guest kernel must have `CONFIG_VIRTIO_BALLOON=y`; an image package
alone cannot provide the driver for the host-supplied kernel. The guest's
configured RAM ceiling and the incarnation's hard cgroup cap remain unchanged.
Ballooning changes how much of that RAM the guest can currently use and releases
the inflated pages' host backing. It does not resize or replace the VM.

**Balloon policy.** A runtime-owned controller samples the device and a fresh,
nonce-matched guest control-port response containing MemTotal, MemAvailable and
major-fault count. Firecracker 1.17's statistics are cached, have no freshness
timestamp, and survive snapshots: a successful GET alone never authorizes
inflation. Available/total memory are bytes; device actual/target pages are
4 KiB, and update targets are MiB. Missing, stale, invalid or mismatched guest
telemetry never permits inflation. The controller requests deflation and backs
off instead of guessing at a safe working set.

The usable-RAM floor is the greater of the effective memory request and 128 MiB.
Balloon-enabled hosts reject Firecracker cold-boot requests below 128 MiB before
accepting reservation or launch intent, so the safety floor is charged to
admission. Existing resident guests and memory checkpoints with smaller legacy
requests remain resumable without changing their frozen resources: they are
unmanaged, and any restored balloon is first requested to deflate fully. A
filesystem-only restart or new cold boot still requires at least 128 MiB.
Inflation retains at least the greater of 256 MiB and 10% of currently usable
RAM as workload headroom (bounded by the guest limit), plus a 64 MiB surplus
deadband to avoid oscillation. It requires two fresh healthy observations no
more than five seconds old and a settled device target, and advances by at most
256 MiB per one-second tick. It never
inflates below the floor. Low guest availability, increasing major faults,
counter resets or unexpected autonomous balloon deflation request prompt
full deflation and a 60-second no-inflation cooldown. This is conservative
cooperative reclamation, not a promise that a sudden allocation can never fail.
The guest may deflate the balloon itself on OOM; the controller must not
immediately fight that decision by reinflating it.

Each incarnation owns its polling work. Polls/API writes have bounded deadlines
and cannot outlive deletion or run concurrently with pause, filesystem freeze,
memory capture or teardown. Resume/restoration starts with fresh policy state;
saved telemetry never counts as a healthy observation. A failed freeze/thaw
stops polling and requests full deflation before leaving the incarnation
unmanaged; failed deflation remains an explicit lifecycle failure. Memory
snapshots retain the exact balloon device and state; restore does not hot-add a device to an old
snapshot. Old snapshots without one remain unmanaged. Cold boot is required to
add a balloon to an existing VM; toggling host configuration does not modify a
running VM. An opted-in cold boot must demonstrate driver statistics and a fresh
guest probe within a bounded startup check before reporting success. Restoring
a balloon-bearing snapshot with ballooning disabled, a legacy request below
128 MiB, or an older guest without the probe first requests full deflation after
resume, then leaves it unmanaged;
a failed deflation is reported, not claimed safe. Unsupported guest telemetry or
device state is never silently treated as successful reclamation.

Host pool limits and admission safeguards remain necessary. No free-page
reporting or unlimited-memory guarantee is implied. In particular, budget for
full guest ceilings when ballooning is disabled or unavailable, and leave
headroom below the pool's throttling threshold for simultaneous demand.

Firecracker runs in the host's network
namespace, without capabilities: the only network device it can open is its
own tap, owned by the jail UID. All microVMs share that UID (each in its own
chroot and PID namespace).

**Networking.** FULL gives the VM a persistent tap named like the veth it
replaces (`bsbh…`, owned by the jail UID), an isolated port of `bruh-sb0`
with the same MAC, FDB, neighbour and nftables pinning; Firecracker gives the
guest the incarnation's MAC and guestd sets the leased address. Everything in
[Networking](#networking) holds unchanged, and a VM's guest root (which can
craft frames) is held to its address the same way as a Docker sandbox's.
NONE has no network device.

**Guest connection.** Instead of `runsc exec … connect`, hostd dials
Firecracker's vsock socket in the jail (`CONNECT 1024\n`, answered `OK …\n`;
jail paths exceed `sun_path`, so through `/proc/self/fd/<dir>/v.sock`). The
connection, its keepalive and admission are as described above.

## Not implemented

TCP/mTLS, archive, eviction and hydration, memory suspension under gVisor, IPv6 and inbound
networking (port forwarding is client-side, over `GuestService.Connect`).
Per-sandbox disk quotas are not enforced; `minimum_free_bytes` only refuses new
reservations.

## Tests

`cargo test -p bruh-sandbox-hostd` needs no root, network or Btrfs: the catalog,
records and name rules, error mapping, the guest proxy and admission against
an in-memory fake guest (including `Connect`), the host engine against
in-memory storage, images and runtimes (`backend.rs`'s traits; runtime
selection, taps, the one-way snapshot rule), FULL networking's firewall, port
and DNS state against a model of `ip`, `nft` and `iptables`, and the
Firecracker runtime's decisions and protocols: limits, `vm.json`, the
jailer's and `mkfs.ext4`'s arguments, the initramfs, sealing, the console
bound, the API client and the vsock handshake against fake sockets. Balloon
coverage includes deterministic pressure/freshness/rate/floor decisions,
nonce-bound telemetry, legacy restores, freeze/pause gating and draining an
in-flight PATCH before teardown. Booting a microVM through hostd needs root,
KVM and the binaries: run hostd with a `firecracker`
config and the live suite. Run as root, `network::tests::the_kernel_accepts_the_generated_firewall`
also has the kernel check every shape of the generated firewall (`nft -c`,
`iptables-restore --test`; nothing is committed); otherwise it checks nothing.
Privileged storage and runtime
tests are `#[ignore]`d; storage's need root and `BRUH_RUNSC_SCRATCH`, a private
directory on a Btrfs pool, the runtime's doc comments say the rest. The live suite talks to a
running hostd through `Channel::host`:

```sh
BRUH_SANDBOX_HOST=/run/bruh-sandbox-dev/hostd.sock BRUH_SANDBOX_IMAGE=docker.io/library/ubuntu@sha256:… \
  cargo test -p bruh-sandbox-hostd --test live -- --ignored --test-threads=1 --nocapture
```

Its FULL networking tests drive ordinary connectivity checks from sandboxes:
the internet is reachable; a port Docker publishes (`-p`), a container on
Docker's bridge and a listener on a dummy interface, each reachable from the
host, are not; root inside a Docker sandbox that gives `eth0` another
sandbox's address, a free address or another sandbox's MAC (`ip addr add`,
`ip link set address`) gets no traffic through, while its own address works.
They also read the port's pinning back from the kernel. They set up the host
side (a container, a dummy interface) and read nftables as root through
`BRUH_SANDBOX_ROOT`, a command prefix (default `sudo -n`), and remove it again;
the Docker sandbox's image is `BRUH_SANDBOX_DOCKER_IMAGE` (default
`docker-daemon:bruh-sandbox-dind:dev`). `launches_leave_no_zombies_in_the_host`
needs the host on this machine.
