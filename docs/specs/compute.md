# Compute

Initial Docker implementation. The controller runs inside bruh, outside every
sandbox. `bruh-compute` defines the provider-neutral lifecycle/capability interface
and protocol client. `bruh-compute-docker` owns Docker configuration, provisioning,
storage policy, snapshots, setup and access brokers, implementing that interface.
Generic configuration only persists a provider-resolved creation spec;
Docker snapshot-origin validation and image/storage selection must not live in
config or the computer catalog. `bruh-sandbox-guestd` is a small execution/filesystem service with no model,
controller credentials, config manager, or tool catalog. Existing SSH targets remain valid.

## Network-backed providers

Managed compute may use an authenticated network control plane rather than a local
container CLI. Provider configuration and saved creation records select exactly one
backend; existing Docker records keep their serialized shape. Creation freezes the
backend settings before provisioning. Inventory, activation, execution routing and
configuration reconciliation remain provider-independent. Unsupported mounts and
port forwards fail explicitly rather than falling back to another backend.

Control-plane credentials never enter a sandbox or its execution connection.
Network execution carries the same `GuestService` over an authenticated
transport. A provider multiplexes its calls over HTTP/2 connections it owns (one
per provider, per computer or per operation), each persistent for at least one
complete call, including every chunk of a file transfer. A provider may release
idle transports while keeping the logical computer active. Connection loss does
not delete infrastructure; it cancels the calls it carried, as below. This does not add
detached, reconnectable jobs. TLS verification is mandatory for TLS endpoints;
cleartext transport requires explicit operator opt-in for a trusted network.

Snapshot content and lifecycle guarantees are provider-reported/documented: a
backend may capture process memory as well as disk and may need to suspend and
resume its source. `snapshot_connected` advertises whether logical activation may
remain on during capture; it does not promise capture of in-flight operations.
Memory snapshots require execution-session quiescence. A memory-snapshot provider
supporting connected snapshots must atomically fence new execution sessions across controllers
before capture; active operations cause a busy result, never implicit cancellation.
The fence lasts through capture/resume, and clones must not inherit a source's
admission lock. The same logical computer and retained request handles remain usable
after successful capture, without reactivating a revoked target or replaying work.
Other providers require that no agent in the session be attached (every agent
detaches first). Detaching revokes new work,
but accepted operations or old request snapshots may still retain a connection
until released. Failed/cancelled lifecycle calls may have uncertain outcomes;
inspect and recover, never blindly replay execution. Saved snapshot references
block deletion even before a clone has been provisioned.

The Substrate backend's configuration, upstream API pin, limitations, deployment
requirements and recovery procedures live in
[`bruh-compute-substrate`](../../crates/compute-substrate/README.md).

The Google Compute Engine backend (one VM per sandbox, optional Spot, instant-snapshot
capture while the VM keeps running, suspend/stop lifecycle) is configured under
`gce`; its sandboxes share one VPC network, created when absent and never modified or deleted by the provider; its design, auth, limits and recovery procedures live in
[`bruh-compute-gce`](../../crates/compute-gce/README.md). `spot` is a create-only
option accepted by GCE alone; it is frozen in the creation record and existing
records may only repeat their saved value. `max_run_duration_secs` is likewise a
frozen GCE-only create option: GCE stops the VM itself after that much running
time, independent of any controller, so a forgotten VM stops costing compute. Mounts and
port forwards reach the VM's own sshd with the options and pinned host keys of `connect`
(through IAP when configured): SSHFS on an SSH session running the image's `sftp-server`
in `/workspace`, and one `ssh -N -L` per forward that is listening before the call returns.
They hold the same session-owned access leases as other providers, so `delete` is refused
while any is open; snapshots are captured live and need not close them.

`ssh_config` takes a `computer` and gives controller tools that speak SSH themselves (git,
rsync, scp, `tar | ssh`) a native route to a RUNNING GCE VM. It pins the host keys like
`connect`, writes a 0600 OpenSSH config with one `Host bruh-<computer>` that carries exactly the
options of `connect`, and returns `host`, `config_file` and the `ssh`, `git_ssh_command` and
`rsync_rsh` command lines. It never starts a VM, and no token is written: an IAP `ProxyCommand`
is the hidden `bruh compute iap-proxy`, which obtains the provider's token for each connection.
This is not a session-owned resource: there is no process to own and no lease, so it neither
blocks `delete` nor needs closing; `delete` removes the file. Other backends refuse it as
unsupported. Bulk transfers should use it rather than a mount: SSHFS pays a round trip per
file operation.

## Resource requests and burst limits

Providers may distinguish a resource **request** from its **limit**. A request
is an admission-accounting baseline, not eagerly allocated RAM or dedicated CPU
cores. CPU requests also determine relative scheduling weight under contention;
when capacity is idle, a workload may burst up to its CPU limit. Memory is
allocated on demand up to its hard limit. A memory request may receive
best-effort reclaim protection, but is not an unconditional resident-memory
or performance guarantee. Omitted requests retain the provider's documented
bounded behavior; a request must not exceed its corresponding effective limit.

A host that offers overbooking admits baselines against an operator-controlled
pool. CPU limits may sum to more than that pool. Memory limits must fit below the
point where the pool starts throttling unless the operator explicitly opts into
memory overbooking: guests fill their RAM with page cache, and without swap a
pool past its throttle point stalls every sandbox in it. It contains
aggregate sandbox memory use separately from its control plane, retains host
headroom, and refuses new starts under memory pressure. Paused sandboxes still
consume their baseline; suspended sandboxes release it and must pass admission
again on start. Memory pressure may reclaim or terminate sandbox workloads at
the pool boundary; overbooking never promises that all limits are simultaneously
available or disables OOM containment. Providers must distinguish hard containment
from cooperative guest-memory reclamation (such as ballooning).

Requests and limits are frozen in the saved creation spec, round-trip through
inventory, and participate in retry compatibility. An unsupported provider or
host refuses explicit requests rather than silently treating them as guarantees.
Provider-specific controls, configuration, defaults and limitations belong in
the provider documentation.

## Protocol and transport

Every provider reaches a sandbox through `GuestService`
([RFC 0026](../rfcs/0026-sandbox-api.md),
[`proto/bruh/sandbox/v1/guest.proto`](../../proto/bruh/sandbox/v1/guest.proto)),
served by `bruh-sandbox-guestd` inside the sandbox. It is ConnectRPC: one server
answers Connect, gRPC and gRPC-Web over h2c or HTTP/1.1. Generated messages,
services and clients live in `crates/sandbox-api` and are committed; ordinary
Cargo builds do not run code generation.

The guest listens on a private Unix socket, `/run/bruh/guest.sock`. A
`bruh-sandbox-guestd connect /run/bruh/guest.sock` process bridges its stdin and
stdout to that socket byte for byte, and the provider runs HTTP/2 over the
bridge: the Docker provider launches `docker --context <configured-context> exec
-i <instance-id> /usr/local/bin/bruh-sandbox-guestd connect /run/bruh/guest.sock`,
the runsc host `runsc exec … connect`, and Substrate carries the same HTTP/2
bytes in binary WebSocket messages through its actor gateway. No host ports,
sandbox SSH server, or Docker socket mounted inside the sandbox are needed.

`bruh_compute::client::GuestComputer` adapts `GuestService` to the core
`Computer`: `exec` is a `Run` of `bash -c` with the cwd, deadline and a 60 000
byte output limit, stdout and stderr merged in arrival order; `read`, `write` and
`create_dir_all` are `ReadFile`, `WriteFile` and `MakeDirectory`. `entry_exists`
asks `GetGuest` and then uses `ReadFile` with `probe_entry`; a guest without
`read_entry_probe` runs `stat` (which its `PATH` must provide) and confirms
absence with a read. `write`
writes through symlinks like the local computer (a dangling link creates its
target) and replaces the resolved file atomically, so other hard links keep the
old contents. The one exception is an existing writable file in a directory the
guest user cannot write: it is overwritten in place once the stream completes,
so a cancelled write still leaves it unchanged, but the rewrite is not atomic
and hard links see it. A zero deadline is an immediate timeout, never "no
limit". A provider multiplexes a computer's calls over HTTP/2 connections it
owns (one per provider, per computer or per operation); both ends send HTTP/2
keepalive pings, so a silently dead connection fails its calls, and the next
call opens a new one. The guest's keepalive tolerates the sandbox being frozen
(a live snapshot) with a ping in flight.

Commands run in fresh process groups with an absolute cwd. Deadlines, and
cancelling a call (dropping its future, or losing its connection), kill the
process group; the guest reaps the leader and waits until no member of the group
is alive before it reports the call finished. A command that exits on its own
releases its group instead: background processes it started keep running, until
pause, suspension or deletion. Its call ends once stdout and stderr reach their
end, so a background process that keeps them open holds the call (and is killed
with the group at its deadline); detached work redirects its output. HTTP/2
keepalive pings detect a peer that stops answering. Deliberately escaping the
process group is outside this guarantee; a container is not a security boundary
against its own privileged processes. Background tool work holds its call open
like foreground work. Calls are never automatically replayed: a call whose connection was lost
has an uncertain outcome, and reconnection is new access, not proof that the
previous call did not take effect.

The ordinary image uses a real init (Docker's `--init`) for orphan reaping, with `bruh-sandbox-guestd`
as its main process. It runs as UID/GID 1000, not root; provider credentials and
controller environment are not copied into it. Containers share the Docker host's
kernel: root inside a rootful container is not equivalent to root in an isolated
VM. Keep the unprivileged default, dropped capabilities and no-new-privileges.
The development base installs `sudo` and grants `sandbox` (UID 1000) passwordless
guest-root access (`NOPASSWD: ALL`) by default for convenience inside isolated
guests, while still running workloads as UID/GID 1000; whether setuid elevation
is permitted depends on the runtime isolation boundary (blocked by
`no-new-privileges` and dropped capabilities under ordinary Docker and gVisor,
and effective inside Firecracker microVMs and Substrate actors where setuid is
permitted). The development base includes common download/HTTP,
JSON/search, archive, process and network diagnostics plus Python pip/venv; routine
inspection should not require installing curl or ps interactively. The development image includes
OpenSSH client, server and SFTP binaries for future provider-brokered access.
Installing them does not start sshd, expose a port or authorize a key. Host keys
generated by package installation are removed from the image: any future SSH
setup must generate a distinct host identity per sandbox and pin it on the host.

The development image includes Git, curl, CA certificates and an OpenSSH SFTP
server, plus a passwd/home entry for workload UID/GID 1000. It sets
`TMPDIR=/var/tmp` and creates that root-filesystem directory mode 1777, so temporary
compiler/linker output uses persistent sandbox disk; workloads may override it
explicitly. Providers document whether `/tmp` is ephemeral or persisted separately. The DinD derivative inherits this environment
and adds Docker daemon/client and iptables. The ordinary base deliberately has no
Docker engine or host socket. Older or pinned images are not upgraded implicitly.

## Docker provider

The provider uses an explicitly configured Docker context for every invocation.
Lifecycle commands use argv, not shell interpolation. An image must be built or
pulled by the operator; provisioning does not implicitly pull arbitrary images.
The provider creates containers with ownership and creation-request labels.
Creation uses a stable caller-supplied request ID so a lost result can be recovered
without allocating a second container. Persist that ID before calling create.
Inspect/list report provider reality, not cached config assertions. Delete verifies
ownership; attached containers must not be destroyed as a side effect of forgetting
or disconnecting them. Missing owned instances count as already deleted.

Disconnecting, stopping, and deleting are different actions. Config reload and
controller shutdown never implicitly delete infrastructure. A workspace mount is
a separate capability: the byte protocol does not pretend to be a local mount or
copy controller credentials into the container.

## User CLI

User sandbox commands live under `bruh sandbox`, directly using the sandbox API
without an agent or tool call. `mount SB[:PATH] MOUNTPOINT [--read-write]
[--background]` mounts a sandbox locally through the shared managed mount bridge;
`umount MOUNTPOINT` ends it. SSH defaults to `bruh sandbox dial-stdio`. Explicit
saved `remote_command` values are preserved; `bruh-sandbox` is a temporary
compatibility launcher only.

## Model-facing catalog

`await compute.list({})` inside `script` returns known computers, the calling
agent's attachment, session connections, capabilities, working directories and
diagnostics. Computer IDs are plain strings in machine tool schemas, never enums.
Names/cwds/attachments are not interpolated into tool descriptions. Changing the
computer inventory does not add/remove machine tools or change the sudo schema.
Each agent's machine tools run on the one computer it attached
([Computers](computers.md#attachment)); unsupported or revoked targets fail as
ordinary tool results, without local fallback.

Definition stability does not weaken generation revocation: in-flight model
requests retain their execution snapshots; revoked targets refuse new work and
already accepted operations retain their original target. Catalog shutdown still
revokes and removes its entire tool source.

## Configuration and tool actions

`computer_providers` holds named backend templates and SSH hosts
([Computers](computers.md#inventory)); it is the only computer configuration.
Docker entries have a `docker` object with
an explicit `context`, `image` (default `bruh-sandbox:dev`), filesystem policy,
optional `cpu_millis` and `memory_bytes`, and `pids_limit` (default 4096). No CPU
quota is imposed by default; operators should set memory/CPU limits for shared hosts.

Computer management is the top-level `compute` namespace inside `script`, not a
direct action-based tool. Each `compute.<method>` is a nested operation with a
method-specific input schema and no `action` argument. `tools.search('compute')`
discovers the methods; `tools.describe('compute.create')` describes one contract.
Scripts call `await compute.list({})`, `await compute.create({...})`, etc.; the
namespace can also be imported from `bruh`. All methods use the same
controller-owned executor, validation, lifecycle locks, access leases and session
cleanup as before. The old `tools.call('compute', {action: ...})` entry does not
exist. Tool selection uses exact method names, e.g. `--only script,compute.list`;
selecting one method does not grant the others. The registry's no-coordinator
fallback still applies when `script` is excluded.

`compute` supports `list`, `providers`, `provider_add`, `provider_check`,
`provider_remove`, `create`, `inspect`, `attach`, `detach`, and `delete`. The action enum is constant; IDs are strings. Create requires a
computer name and provider name; it provisions the provider template. It saves a
UUID request ID and the original backend settings in the sandbox records file,
`config.yaml.sandboxes.json`, before provisioning. This saved creation spec prevents a changed provider
context/default from silently redirecting management of an existing sandbox.
Retries with the same name/provider recover the same creation request. Failed or
cancelled operations retain the record for retry or explicit deletion.

Create accepts optional `cpu_millis` (1000 = one CPU) and `memory_bytes` overrides.
Omitted values preserve provider defaults. The provider resolves these into its
creation spec before the actor/container is provisioned; immutable supporting
resources may be prepared during resolution. The saved spec freezes the selection.
Retries cannot resize existing computers, and memory-snapshot clones must preserve
the captured machine size. Providers document sizing limits and supporting-resource
ownership; unsupported requests fail rather than silently ignoring limits.

Create also accepts optional `disk_bytes`, the guest root disk's virtual capacity,
where the selected provider/runtime advertises disk sizing. It is independent of
RAM and Docker's optional in-memory store. Omission uses the provider's default
or documented snapshot inheritance. The resolved capacity is frozen in the
reservation and reported in effective resources; retries cannot resize a saved
computer. Filesystem clones may grow the source disk but never silently shrink
it; memory clones preserve its exact capacity. Unsupported providers and older
hosts refuse an explicit value rather than ignoring it. Sparse capacity is not
preallocated space, a host-space reservation, or a host filesystem quota.

Local sandbox hosts offer a per-sandbox `runtime`: `gvisor` is the lightweight,
fast-starting default; `firecracker` is a microVM with a real Linux kernel for
work that needs kernel features, Kubernetes, or heavier build environments. This
is an explicit execution-environment choice, not an automatic resource upgrade:
CPU and memory limits remain separately configured. Hosts advertise the runtimes
they actually offer; clients must refuse an unavailable choice, including an
unavailable default, rather than falling back to another runtime.

Provider templates may choose a runtime, and `compute.create({runtime: ...})` or
`bruh sandbox create --runtime ...` may override it for a new sandbox. The resolved
choice is frozen in the saved creation/reservation spec. Retries, reconnects and
cold starts cannot change it, and an omitted runtime in a legacy record means
`gvisor`. Snapshots retain their source runtime. A gVisor filesystem snapshot may
be cloned into Firecracker as an explicit upgrade to a real-kernel environment;
a Firecracker snapshot must stay on Firecracker and cannot be downgraded to
gVisor. The standalone CLI's omitted `--runtime` selects the advertised host
default; compute provider configurations default to explicit `gvisor`. Runtime offers
and a saved computer's selected runtime are discovery data in `compute.providers`
and `compute.list`, not dynamically rewritten tool schemas.

Outbound-network policy is provider-specific and explicit in provider configuration.
Creation may install an opted-in policy, including for clones, but must not replace
an existing operator-managed policy or expose controller credentials. Policy setup
failure retains the creation record for recovery rather than reporting a fully ready
computer. Changing defaults does not silently alter saved computers.

Records are bruh-owned state, written atomically (temporary file, fsync, rename)
under the config write lock; they are never written to config.yaml. A separate
lifecycle lock serializes create/delete across sessions sharing that config file.
Deletion removes the record only after container and owned storage deletion
succeed; a concurrently replaced record is retained. Removing a record by hand
forgets an instance; it does not destroy it. Removing a template does not erase saved records
or their original connection settings. Templates affect future creations only.

Create attaches nothing. Attach connects the saved record's exact spec, or shares
this session's existing connection to it, without provisioning or restarting
anything; detach returns the calling agent to `local`. Both affect only the
calling agent and only this session. Inspect queries actual provider state; list
reports saved targets and attachments, not a claim of provider health. Delete is
explicitly destructive, terminates work in that sandbox, and revokes it for every
attached agent.

## Opt-in privileged Docker-in-Docker

Docker-specific runtime options belong to `bruh-compute-docker`, not generic config
or the guest daemon. `privileged` and `dind` default false and are omitted when false so
legacy creation hashes do not change. `provider_add` exposes both flags; changes to
an existing template/spec are refused as before. Ordinary sandboxes retain dropped
capabilities and no-new-privileges. Privileged sandboxes instead use `--privileged`:
this is trusted-code execution with substantially weaker host isolation, not a
security boundary for hostile workloads. Neither flag mounts the host Docker socket.

`dind: true` requires explicit `privileged: true`, an image declaring
`dev.bruh.compute.dind=1`. The dedicated
`bruh-sandbox-dind:dev` image is built explicitly from the development base. Passive
setup and creation check the image/runtime match in both directions. The provider
never silently installs a daemon or enables privilege. `provider_add` selects the
DinD image when dind is selected without an image override on the ordinary default.

DinD uses a private cgroup namespace (Linux cgroup v2), a private root-owned tmpfs
at `/run`, and a labeled, deterministically named Docker-data volume at
`/var/lib/docker`. It is not a host bind or anonymous volume. Container creation
checks ownership before reusing either owned volume. Failed creation reclaims both
only after independently proving no container exists. Delete retries reclaim owned
Docker data even after the container was already removed; host binds remain untouched.
Inner images, containers and caches live in that data volume and are deleted with it.
No inner images are pulled by provisioning; workload Docker operations may pull them.

The image's root bootstrap prepares only its private cgroup subtree, starts dockerd
on a Unix socket (no TCP endpoint), waits for `docker info`, then starts `bruh-sandbox-guestd` as
UID/GID 1000. The socket is group-accessible to that user. `DOCKER_HOST` selects that socket;
`TESTCONTAINERS_HOST_OVERRIDE=127.0.0.1` makes nested published ports resolve inside
the sandbox rather than to the outer Docker host. Bootstrap supervises both
processes; either exiting fails the container, and signals initiate bounded shutdown
of both. The daemon is infrastructure-owned, not a model command that outlives its
execution lease. Provider creation waits for readiness and retains the creation
record/container on startup failure. There is no restart loop or host fallback.

The internal Docker socket grants effective root authority in the privileged sandbox,
regardless of shell UID. Workload memory/PIDs/CPU are still governed by outer limits.
Old containers are not upgraded or migrated automatically. Ordinary snapshots cannot
silently enable privilege or DinD.

**implemented.** DinD snapshots capture the sandbox and deliberately not the nested
Docker state. With image-backed workspace storage, `snapshot` commits the container
as for any sandbox; the one mount it accepts is the provider-owned Docker-data volume
at `/var/lib/docker`, which commit omits. Any other mount still refuses the snapshot.
`create_from_snapshot` gives the clone its own new, empty Docker-data volume, so it
starts with no nested images or containers. The committed image keeps
`dev.bruh.compute.dind=1`, so the runtime match check makes a DinD snapshot clone
only into a DinD sandbox.

Capturing nested state was tried and rejected. Inner storage in the container layer
needs `fuse-overlayfs` (native overlay2 cannot nest), and both Docker 26 and 29
commit or build some opaque-directory replacements wrongly under it; it also made
nested Postgres readiness about 2.8× slower than overlay2 on the volume. The outer
commit additionally misreads the inner `.wh.*` whiteout files as its own.
`examples/dind_snapshot_smoke.rs` is the live check.

## Optional snapshots

Snapshot operations belong to the stable `compute` namespace API and the provider
interface, not model-written Docker commands. Providers opt into `snapshot`,
`list_snapshots`, `create_from_snapshot`, and `delete_snapshot` independently.
Each optional method defaults to an explicit unsupported-operation error;
capabilities are discovery data, never dynamically generated tool schemas.
`providers` reports provider capabilities; `inspect` reports capabilities for the
saved sandbox's storage configuration. Capability support is not a health check.

- `snapshot(computer, snapshot)` captures provider-defined state under a new provider-scoped
  name. Repeating the same name/source returns the original snapshot, not a new
  capture. A different source with that name fails. Use a new name to recapture.
  `sandbox_host` snapshot names allow 1–63 lowercase letters, digits, hyphens and
  dots, with a letter or digit at both ends; empty names, dot-only names and path
  components are invalid. Snapshot names are metadata, never hostnames or storage
  paths, and their immutable IDs remain canonical lowercase UUIDs. Sandbox names
  retain their stricter hostname-safe validation.
- `list_snapshots(provider)` returns immutable IDs, names, source request IDs and
  creation timestamps. IDs are scoped to the provider's backend/context.
- `create(computer, provider, snapshot?)` accepts an immutable snapshot ID returned
  by discovery. The Docker provider resolves this to its pinned image/storage spec,
  including its own origin metadata. Generic config persists that resolved spec
  before creating resources, without interpreting snapshot IDs or storage choices. Retries retain that origin even if the provider template changes;
  explicitly conflicting retry options fail. Omitted options recover the record.
- `delete_snapshot(provider, snapshot)` removes only the selected owned snapshot,
  never sandboxes or global caches. Saved sandbox origins block deletion, including
  failed creation records. Docker also refuses images used by containers.

Docker implements snapshots as labeled, locally tagged images via `container
commit --pause=true`, and clones as new containers referencing the immutable image
ID. Each clone gets its own writable layer; it never shares writable storage with
the source or snapshot. Image creation is not guaranteed to be instant or a native
filesystem reflink; sharing/copy-up behavior depends on Docker's storage driver.
OverlayFS may copy an entire inherited file on first write. Deleting a sandbox
reclaims its writable layer, not its snapshots. Snapshots retain image layers until
explicit deletion and until other Docker references no longer need those layers.
No implicit pull, push, export, or prune occurs.

Docker snapshots require `filesystem: {type: image}`: `/workspace` is in the
container's writable layer. Existing volume defaults remain unchanged. `create`
and `provider_add` accept a filesystem policy; creating from a snapshot selects
image storage unless an explicitly incompatible policy is supplied (an error).
Volume, bind and tmpfs workspaces cannot be captured by Docker commit and are
rejected, as are unexpected additional container mounts and image-declared volumes.
Never return a successful snapshot that silently omits the workspace.

A snapshot captures the whole container filesystem, including installed files,
home and workspace contents, not RAM, live processes, port forwards or controller
state. Files containing secrets are included: do not snapshot credentials you do
not want retained. Running containers are paused by Docker during commit and then
resumed; stopped containers remain stopped. This is filesystem/crash consistency,
not an application transaction checkpoint. Quiesce databases/writers first. A long
pause can interrupt clients or expire daemon leases; bruh's own guest calls wait
through it, up to Docker's 120-second command limit, rather than failing. Mounts/forwards must be closed
before snapshotting, using the same exclusive access lease as deletion.

Snapshot mutations use the controller lifecycle lock. Direct Docker operations and
controllers with different config files are outside that serialization guarantee.
A timeout/cancellation can have an uncertain daemon-side outcome; discover/retry
before recapturing. Retained labeled images are discoverable even if a response is
lost. Names are not silently overwritten by an ordinary retry. Image IDs, ownership
and format labels are checked before clone/delete; arbitrary images are not managed
snapshots. Removing a provider template does not delete its snapshots.

## Optional lifecycle and checkpoint residency

Infrastructure lifecycle remains separate from `Computer` execution and catalog
activation. Providers may independently advertise pause, start, filesystem
suspension, memory suspension, checkpoint archive/eviction/hydration, operation
lookup and lifecycle/snapshot inspection. Unsupported defaults leave existing
providers unchanged. These capabilities are inventory data; the compute action
schema remains constant. The local sandbox host (config key `sandbox_host`) is
documented in [`bruh-sandbox-hostd`](../../crates/sandbox-hostd/README.md) and its
API in [RFC 0026](../rfcs/0026-sandbox-api.md); bruh's client of it is
[`bruh-compute-sandbox`](../../crates/compute-sandbox/README.md).

Pause freezes a resident runtime. Start explicitly thaws it or starts an existing
filesystem-suspended identity; it never creates a replacement identity. Filesystem
suspension stops processes and retains persistent filesystem state for a cold
restart. Memory suspension is a distinct promise and must never silently degrade
to filesystem-only. Attach/detach still describe tool routing, not power
state, hydration or provisioning. Native execution against an unavailable target
fails without a local fallback.

Checkpoint residency applies to one immutable generation, not a moving live head:
local, verified local-and-remote, or verified remote-only. Local means the compute
host, not its controller. Archive retains local data; eviction is a separate,
revision-checked operation allowed only after that generation and its required
dependencies are recoverable remotely. Hydration does not start a sandbox.
Checkpoint-ID operations and inventory remain usable after source deletion.

Providers supporting durable lifecycle mutations accept an operation UUID and an
expected revision. Controllers journal intent before submission; host authorities
retain deduplication identity, expose operation lookup beyond the last operation,
and fence every controller before destructive transitions. Every mutation retry
submits the original action, target, expected revision and operation UUID through
the same mutation method. A local journal, whether newly written or preexisting,
does not prove that a remote operation with the same UUID belongs to that intent.
An ID-only operation lookup must not replace submission or turn a submission
error into mutation success without proof of the full remote intent. The explicit
`operation` action is a read-only historical lookup, not mutation validation or
current observed instance state (creation request IDs instead inspect the sandbox).
Mutation responses retain `recovered:false`: the generic provider response does
not distinguish fresh acceptance from remote deduplication, and a preexisting
local journal must not be used to infer recovery. An accepted host operation can
outlive the waiting client. Cancellation, timeout or a lost reply retains the
journaled UUID and exact intent for retry or explicit lookup; none is proof of
rollback. Interrupted file/command operations are never replayed across runtime
incarnations.
A logical computer can admit a new operation against the explicitly started current
incarnation without rebinding an old admitted operation.

Creation backends requiring cross-controller reference protection reserve and pin
a source before the frozen clone origin is saved, then provision only after the
config write. Uncertain save outcomes retain that reservation. Existing providers
without this preparation contract keep their current creation path; local config
locks alone are not a cross-controller authority. Infrastructure ownership outlives
frontend connection leases, while frontend tool operations still end with their
owners. Backend implementations document their supervision and recovery guarantees.

## Filesystem strategy and reclamation

The workspace is `/workspace` inside the sandbox. Native workload I/O never passes
through the controller, protobuf connection, or FUSE. File tool transfers use
bounded RPC chunks, independently of workloads running directly on the filesystem.

- `filesystem: {type: image}`: workspace in the container writable layer. Supports
  Docker-native disk snapshots and independent CoW clones. No workspace volume is
  created; deletion reclaims the writable layer. This trades volume performance
  for image-layer sharing and copy-up behavior.
- `filesystem: {type: volume}` (default): a Docker named volume with the same
  ownership/request labels as the container, deterministically named from the
  request ID. Native filesystem access bypasses the container writable layer.
  Survives stop/reconnect, but explicit deletion removes it. Delete retries can
  find and reclaim it even if a previous attempt already removed the container.
- `filesystem: {type: tmpfs, size_bytes: ...}`: a bounded RAM-backed workspace.
  Contents are lost on stop and storage is automatically reclaimed. Memory use
  counts toward the container's configured memory limit.
- `filesystem: {type: bind, source: /absolute/docker/host/path}`: an explicit
  operator-owned directory on the Docker host. Must already exist and be writable
  by UID/GID 1000. It is NEVER recursively deleted. This policy deliberately opts
  out of automatic workspace reclamation; no guessed local path or directory is used.

The container writable layer and container-owned anonymous volumes are removed
with the container. Only correctly labeled named volumes are reclaimed; no global
prune. Failed creation reclaims its owned volume only after an independent inspect
confirms no container exists; uncertain failures retain recoverable identity.

A remote Docker volume is not a controller path; controller access uses SSHFS
through the sandbox access broker, not a guessed Docker-host directory.

## Agent-driven provider setup

Provider setup is part of the controller-side `compute` namespace, not a separate
terminal command. `provider_add` takes `provider` and either `host` (an SSH
Docker host, optionally `ssh://user@host:port`) or an existing Docker `context`.
`image` optionally overrides `bruh-sandbox:dev`; new templates default to owned
volumes. Existing provider names are never silently repointed or overwritten.
Repeating add resumes setup/checks, including after a partial context creation.
`provider_check` checks a saved template without modifying it. `provider_remove`
removes only the template and refuses while saved sandboxes reference it.

This deliberately composes with the agent's host tools: setup does not duplicate
an SSH administration agent. It uses the operator's existing SSH config/agent.
SSH probes require batch mode, strict host-key checking and no agent forwarding.
Unknown/changed host keys, missing authorization, unavailable Docker, and missing
or incompatible images produce structured blockers and remediation instructions.
The agent can use host tools to inspect fingerprints, arrange a dedicated key,
install its PUBLIC key, or build the image, then retry the same add call. Those
privileged/trust-changing actions require user authorization; setup never silently
accepts host keys, installs keys/software, grants Docker access, forwards an agent,
or copies credentials. Configure the same noninteractive SSH policy in the SSH
alias used by Docker, which continues to use the operator's SSH configuration.

For `host`, bruh creates a deterministically named Docker context, marked with an
ownership description. It checks both endpoint and marker before reusing one;
collisions fail rather than updating another context. Existing contexts passed
explicitly are inspected, never modified. Neither path changes the default Docker
context. Configuration is saved atomically only after checks pass; unrelated and
concurrent configuration changes are preserved. Add/remove serialize with sandbox
lifecycle actions using the existing lifecycle lock.

Checks inspect the Docker server and the image's `dev.bruh.compute.protocol`
label, which the sandbox image declares. This is a passive compatibility check,
not proof of image safety or a runtime handshake; setup does not execute arbitrary
images or provision a test sandbox. `attach` remains authoritative: it checks the
container's label and that its guest answers GuestService.
Image preparation is explicit, never an implicit pull. Removing a provider leaves
Docker contexts, SSH configuration, keys and remote resources untouched, and reports
that fact. These can be shared by other configurations/controllers and are not
owned by a template record alone.

## SSHFS mounts (controller-side tool actions)

`compute mount` takes a managed `computer`, an absolute controller `mountpoint`,
and `read_only` (default true). It mounts that existing sandbox's `/workspace`;
no replacement sandbox or bind-storage conversion is required. `compute unmount`
takes `computer` and optionally `mountpoint`; a computer has at most one mount, and
a given mountpoint that is not that mount's is refused and changes nothing.
`list` includes this session's mount records and diagnostics.
These are controller management actions, not routed execution on the sandbox.
Docker and `sandbox_host` sandboxes support mounts and forwards; the transports
below differ, the contract in this section and the next does not, except where a
provider is named.

Bruh owns a foreground SSHFS process in passive (stdin/stdout SFTP) mode. For
Docker it is joined to a
`docker --context ... exec -i <verified-container> python3 ...` data adapter,
joined by a private socket pair. A guest-call-owned broker owns OpenSSH SFTP in the
sandbox (see TCP forwards and access shutdown below). Docker already authenticates the
transport, including SSH Docker contexts. No second SSH server, exposed sandbox TCP listener,
SSH keys, agent forwarding or credential injection is needed in the sandbox.
OpenSSH SFTP must be installed in the image; SSHFS with `contain_symlinks` support,
FUSE and fusermount3 must be installed on the Linux controller. Missing prerequisites
are tool errors, never automatic package installation.

Mounts are owner-only, nodev/nosuid/noexec. Read-only is enforced both by SSHFS and
SFTP's `-R` mode. Absolute/parent-traversing symlink targets are rejected by
`contain_symlinks`; no `follow_symlinks`, `allow_other` or automatic reconnect is
used. This is not a chroot: the SFTP process has the sandbox user's filesystem
permissions. Likewise, running host Git/gh on untrusted repository configuration
or hooks can access host credentials; noexec does not make host tools safe.

Directories must be absolute, canonical, controller-owned and not group/world
writable. A missing final directory is created mode 0700; existing directories
must be empty and not already mounted. No local directory is deleted on unmount.
Entries/attributes/directory listings are uncached; mmap remains usable and
writeback caching is not enabled. This is not distributed coherent storage: avoid
concurrent edits to Git state from sandbox and host. Native sandbox workloads do
not traverse this mount.

A mount has its own transport and survives detaching. A session-owned record
is retained from process startup, even if the mount call is cancelled. One mount
per sandbox/config is protected by an OS file lock, also checked before deletion.
Deletion refuses while another session owns that mount lease. Explicit unmount is
non-lazy, checks mount identity and reports busy mounts without killing their
processes. Transport failure is reported, not remounted or silently converted to
local storage. Mount records remain available for cleanup after process failure.
Normal controller exit attempts ordinary unmount; busy mounts are left disconnected
on process exit and may need manual fusermount3 -u recovery. Direct Docker actions
or controllers with other config files remain outside the local lease guarantee.

For `sandbox_host`, SSHFS's stdin/stdout are bridged to an interactive
`GuestService.Exec` of the image's `sftp-server` (`-d /workspace`, `-R` when
read-only) through the host's proxy, over the provider's own connection (a socket
or `ssh://`). The mount options and directory rules are the same. sftp-server's
diagnostics kept by the controller are bounded (16 KiB). Unmounting a mount that
never appeared first stops SSHFS, so no mount can appear after its leases are
released.

## TCP forwards and access shutdown

`compute forward_port` takes `computer`, `remote_port` (1–65535) and optional
`local_port` (0/omitted allocates a free port). It binds only `127.0.0.1` on the
controller and reaches loopback inside that existing sandbox: Docker uses
`127.0.0.1:<remote_port>`; GCE uses `localhost:<remote_port>`, which the VM's sshd tries
address by address (`::1`, then `127.0.0.1`); `sandbox_host` uses the guest's default loopback
selection described below.
`unforward_port` takes `computer` and the returned `local_port`. Repeated equivalent
requests reuse the session's forward. `list` reports listeners and recent errors.
This is TCP, including HTTP/WebSockets; not UDP, public exposure or Docker-host
port publishing. The application is started separately using normal sandbox tools.

For Docker, both mounts and TCP forwards use a Python broker on a private Linux abstract
Unix socket, run as one long `GuestService` call on its own connected computer;
data connections use Docker exec
stdio adapters. Python/OpenSSH already ship in the sandbox image. There are no
new network listeners except the requested controller loopback listener, no
socket/pid files, and no untracked remote daemon. The broker and its children are
killed by the guest daemon when that call is cancelled or its connection is lost
(HTTP/2 keepalive declares a silent peer dead after about 30 seconds). Data adapters exit when the broker closes their sockets.

For `sandbox_host`, each accepted connection is one `GuestService.Connect` with
an empty host and the requested remote port through the host's proxy; there is no
broker. The guest tries `127.0.0.1` first, then `::1` if IPv4 fails, without DNS
and within one connection deadline. An explicitly supplied host in the Connect
API stays explicit and does not use this fallback. Closing the call closes the
sandbox-side connection.

Each forward bounds concurrent connections to 32 and rejects excess connections.
Docker forwards preserve TCP half-close in both directions. A `sandbox_host`
forward passes the local end of file on as a half-close, but the remote end of
file closes the whole local connection. For Docker, idle data sockets expire after
ten minutes and access brokers (including mounts) have a 24-hour command deadline;
idle mounts have no ten-minute data timeout. `sandbox_host` forwards and mounts
have no idle or lifetime bound: they end with the session, an explicit
unforward/unmount, the sandbox stopping, or the host connection failing (HTTP/2
keepalive). Long-lived applications should use heartbeats and recreate a forward
after its lifetime ends. No connection is silently replayed or redirected to a
replacement container.

Mounts and forwards share a sandbox access lease; delete obtains an exclusive
lease and refuses until both are closed. Snapshots take the same exclusive lease
for Docker; `sandbox_host` captures a running sandbox live, so its mounts and
forwards stay open. A separate mount slot prevents multiple
sessions mounting the same sandbox/config. Ordinary tool disconnect does not end
these explicit access leases. Normal session shutdown explicitly closes listeners,
active streams, brokers and transports, and attempts non-lazy unmounts. RAII also
aborts owned tasks/processes on error/unwinding. A stopped frontend/finished
session must not leave live forwards. Busy mounts are reported and disconnected,
not lazily detached; hard process death can leave stale FUSE mounts requiring
manual unmount, but the daemon lease bounds the lifetime of sandbox-side work.
