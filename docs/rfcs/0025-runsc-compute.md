# RFC 0025 — A runsc compute provider with checkpointable user filesystems

**Status:** rollout slices 1–2 implemented, first as `bruh-compute-runsc` and
`bruh-runsc-hostd`, now [`bruh-sandbox-hostd`](../../crates/sandbox-hostd/README.md):
local lifecycle, filesystem suspension, checkpoints and clones. Slice 3 (S3 archive, eviction, hydration) and slice 4
are not implemented. [RFC 0026](0026-sandbox-api.md) replaces the host's control
socket with a public ConnectRPC API and renames the parts: the host service is
`bruh-sandbox-hostd`, the guest daemon `bruh-sandbox-guestd`, and the bruh
provider `bruh-compute-sandbox`.

Extends the [compute provider seam](../specs/compute.md) and
[computer inventory](../specs/computers.md). Does not replace the Docker, Substrate,
or SSH implementations. If accepted, provider-neutral contracts move into the
compute spec; runsc, OverlayFS, Btrfs, image and object-store details belong in the
new provider crate's README and implementation documentation.

## Decision

Build a Linux-local compute provider using **gVisor's `runsc` directly**, without a
Docker daemon or containerd:

- Docker/OCI images supply reusable, immutable base filesystems.
- Provider-managed files are assembled or mounted when a sandbox starts.
- Host OverlayFS combines the managed filesystem with a per-sandbox writable user
  layer. `runsc` receives the merged rootfs through an OCI runtime bundle.
- The user layer lives in Btrfs. Checkpoints snapshot **only that layer**, not the
  merged rootfs or another copy of the managed base.
- A suspended sandbox can retain its local filesystem indefinitely. An immutable
  checkpoint can also be uploaded to S3-compatible storage, then optionally
  evicted locally. Upload and eviction are separate operations.
- A host service owns runtime processes, mounts, admission and durable lifecycle
  state. Sandboxes may remain hot independently of frontend connections.

The checkpoint's user bytes are separate from its dependencies. A checkpoint
manifest still identifies the base image, compatible managed assets and filesystem
profile needed to reconstruct the rootfs. Recreating managed files at mount time
is not permission to silently replace the OS underneath an old user layer.

**Filesystem-only suspension is a cold stop/restart, not process continuation.**
The first implementation supports it explicitly. Memory-preserving suspension is
a separate, initially unsupported capability; it requires coordinated gVisor and
filesystem checkpoints.

## Why

An agent needs an inexpensive place to modify a repository, install dependencies,
try migrations and discard unsuccessful experiments. Several agents should be
able to fork the same state without duplicating an entire development environment.
An inactive sandbox should not require resident RAM, and a long-inactive one
should not require local SSD space.

The current Docker provider captures image-backed filesystems with container
commit. Volume-backed workspaces cannot be captured that way. It also couples
filesystem composition to Docker's image and storage machinery. Substrate offers
a different, remote execution and snapshot backend. This proposal provides an
explicit local storage/runtime implementation, not a change to either backend.

Existing pieces are useful but do not yet implement this design:

- [`Provider`](../../crates/compute/src/lib.rs) separates infrastructure lifecycle
  from core execution. It has create/delete/connect and optional immutable
  snapshot methods, but no public pause, suspend, start or residency mutations.
- [`Computer`](../../crates/core/src/computer.rs) is the execution/filesystem
  interface. Storage administration does not belong there.
- [Compute configuration](../specs/compute.md#configuration-and-tool-actions)
  freezes creation identity before provisioning. It is not a runtime state journal.
- Existing CLI lifecycle locks are tied to a configuration path. They cannot
  serialize different controllers operating on the same host resource.
- `sandboxd` already provides bounded file/command operations and connection
  leases. Its existing admission fence is not a durable host lifecycle registry.

## Goals and non-goals

Goals:

- Shared image bases, independent writable sandboxes and inexpensive local forks.
- Prepared filesystems and managed file injection before application execution.
- Precisely defined running, paused, suspended and offloaded states.
- Durable, discoverable transitions that survive lost responses and controller
  crashes without duplicate provisioning or premature deletion.
- A path from local checkpoints to remote durability and local reclamation.
- Existing computer tools and compute protocol, without local-execution fallback.
- Provider credentials and host administration outside the sandbox.

Not in the first implementation:

- A Docker-compatible daemon/API, Dockerfile builder, registry service or scheduler.
- General CSI integration, a custom Gofer filesystem, or a new guest filesystem.
- Arbitrary host mounts, privileged workloads, nested Docker, devices or kernel
  modules. An OCI image is not a guarantee of gVisor workload compatibility.
- Transparent rebasing of old user changes onto a different OS image.
- Live migration, automatic network-session continuation, reconnectable bruh tool
  jobs, or cloning an agent's conversation/runtime task table.
- Memory checkpoints, live filesystem checkpointing, incremental remote streams,
  demand paging from S3, or automatic temperature/retention policies.
- A multi-tenant remote control plane. The initial host service is local to one
  operator trust domain; sandboxes are still treated as untrusted workloads.

## Alternatives

- **Snapshot a complete Btrfs rootfs.** Simpler local composition and extent-level
  sharing, but a full remote stream also exports the base. Avoiding that needs
  incremental streams tied to managed-base parents. The chosen upper-only payload
  keeps user archives separate from image distribution from the outset.
- **Use the existing Docker provider.** Remains supported, but its commit/image
  lifecycle is not the direct runsc and native user-state lifecycle proposed here.
- **Use gVisor's writable overlay and filesystem snapshots.** A valid different
  backend, but not ordinary host upper files managed by Btrfs; it also introduces
  its own snapshot-format/runtime compatibility contract.
- **Use only hot/warm/cold states.** These names conflate execution, local presence
  and remote durability. Keep them as possible policy/UI labels over explicit
  execution and generation-specific residency instead.

## Amendment: no host OverlayFS (profile `btrfs-snapshot-v1`)

**Supersedes the OverlayFS composition in sections 1, 2 and 6 below.** Found
under write load: with the base subvolume as the lower and the working-set
subvolume as the upper, OverlayFS treats both layers as one filesystem (one Btrfs
superblock), but Btrfs subvolumes have overlapping inode numbers, so files in
different layers report the same `(st_dev, st_ino)`; `xino` is ignored for
same-filesystem layers. gVisor's gofer identifies files by that pair and served
base files in place of new ones: silent corruption.

A working set is now a **writable Btrfs snapshot of the base subvolume**, and
runsc's rootfs is that subvolume directly: one subvolume, unique inode numbers,
no copy-up. Btrfs shares every unchanged extent with the base, so a sandbox
still costs only what it changes. A checkpoint is a read-only snapshot of the
working set; a clone is a writable snapshot of a checkpoint.

Managed, provider-owned content stays out of the user's filesystem as before:
the guest daemon (`/opt/bruh`), `/run/bruh`, `/etc/resolv.conf` and other
runtime files are read-only or ephemeral OCI mounts. Their contents are never
written into the working set; only empty mount-point stubs may be (runsc can
create an empty `/etc/resolv.conf` when the image has none). What is lost is the user layer as a separate artifact: an archive
ships it as an incremental `btrfs send -p <base>` stream against the base's
subvolume, which must then exist (or be sent once) on the receiving side, and a
checkpoint cannot be rebased onto a different base. Working sets of the
OverlayFS profile are not migrated.

## 1. Filesystem composition

A rootfs is the tree exposed as `/` inside the sandbox, not necessarily a disk
image or a separate mount. Here it is a host OverlayFS mount:

```text
managed OS base       [read-only, shared, OCI image digest]
managed file layer    [read-only, shared, optional, versioned]
          +
user upper            [writable, private, Btrfs-backed]
          |
          v
host OverlayFS merged rootfs
          |
          v
OCI bundle -> runsc -> sandbox /

Additional OCI mounts:
  /opt/bruh           read-only managed runtime assets
  /run/bruh           ephemeral per-incarnation identity/configuration
  /proc, /dev, tmpfs   virtual/ephemeral runtime filesystems
```

OverlayFS upper entries win over lower entries. Among lowers, the managed file
layer precedes the OS base. All ordinary sandbox writes go to the user upper,
including modifications or deletions of files originally supplied by a lower.
The user layer is therefore **writable sandbox state**, not just source files.

Explicitly disable gVisor's additional writable root overlay with
`--overlay2=none`. Otherwise rootfs writes can live in gVisor's own tmpfs overlay,
not as the ordinary upper files we intend to checkpoint. Gofer/directfs remains
gVisor's normal host-filesystem access path; no Btrfs-aware guest backend is needed.

### Host layout and OverlayFS metadata

An illustrative host-service-owned layout is:

```text
managed/bases/<base-id>/rootfs/            immutable materialized image
managed/files/<managed-id>/rootfs/        immutable ordinary file injections
managed/assets/<asset-id>/                read-only runtime mount sources
sandboxes/<id>/working/<workset-id>/      Btrfs subvolume
  upper/                                 persistent user changes
  work/                                  OverlayFS scratch, same subvolume
checkpoints/<checkpoint-id>/              read-only Btrfs subvolume
bundles/<incarnation>/config.json         host-controlled OCI configuration
mounts/<incarnation>/rootfs/               transient merged mount
```

The upper and work directories must support OverlayFS's same-filesystem rename
requirements; keep them in the same Btrfs subvolume. No two live overlays share an
upper or work directory. A clone gets its own writable subvolume and fresh work
directory. Bundles, control sockets and host credentials are outside the rootfs.

The initial checkpoint path requires a stopped runtime and unmounted overlay.
Only then clean the service-owned work directory and take a read-only snapshot of
the user subvolume. Its logical payload is `upper/`; the work directory is empty
scratch, not restored runtime state. Never reuse a captured active work directory.

Whiteouts, opaque-directory markers, ownership, hard links, capabilities and
OverlayFS xattrs are meaningful user state. Preserve them with Btrfs snapshots and
send/receive; a plain recursive file copy is not an equivalent checkpoint.

The filesystem profile is versioned and probed. Initially disable OverlayFS
features that bind uppers to transient lower identities or create external lower
metadata dependencies, including `index` and `metacopy`; validate redirect and
inode-number settings as part of the profile. Relocating or reconstructing a lower
must not silently invalidate a restored upper. Mount options and compatibility
checks are implementation obligations, not assumptions based on kernel defaults.
Unsupported host/kernel/filesystem combinations fail the provider check.

### What is and is not captured

The user checkpoint captures the upper's persistent files and deletion metadata.
It does not capture the managed base, injected mount contents, mount objects,
tmpfs, RAM, sockets, forwards or controller state. Copied-up inherited files can
make the upper large; do not promise that OverlayFS copy-up costs only the bytes
an application changed.

For the first implementation, `/workspace` is inside this captured rootfs. Reject
additional writable persistent mounts and nested user-created Btrfs subvolumes
rather than report a successful checkpoint that omits their state. Read-only
managed mounts and declared ephemeral mounts are allowed and listed by inspect.
Btrfs snapshots do not recursively include separate subvolumes or mounted content.

## 2. Base images and preparation

Accept Docker/OCI registry images as **base sources**, not as runtime containers.
`runsc` consumes an OCI runtime bundle, not an image reference.

Resolution must:

1. Select the requested OS/architecture/variant and pin the resolved image
   manifest/config/layer digests. A mutable tag is input convenience, not identity.
2. Fetch and verify blobs, then apply image layers with an OCI-aware unpacker.
   Respect image whiteouts and opaque directories; do not merely untar each layer.
3. Materialize a read-only base cache entry and record the unpack/profile version.
4. Resolve the final application command, environment, user and working directory
   from image configuration plus explicit sandbox overrides.
5. Persist the resolved creation spec before provisioning the sandbox runtime.

Skopeo and umoci are candidate pull/unpack tools, not dependencies selected by this
RFC. Registry credentials remain with the host service. Extraction must reject
path/hard-link escapes and unsafe host-side metadata; no image code or hooks run
on the host. Partial downloads and unpacking stay in staging until verified.

Image `ENTRYPOINT`, `CMD`, `ENV`, `WORKDIR` and `USER` are configuration inputs,
not commands for the host. The provider's default workload is unprivileged; an
image requesting root cannot silently override that policy. Resolve names using
the image's account files, not host account lookup, and report conflicts. Reject
image-declared volumes until there is an explicit capture policy. Exposed ports
do not publish ports; Docker health checks and privileged flags are not imported
as host behavior. The final selected settings are frozen in the saved spec.

The runtime init and sandboxd supervisor are provider-owned. Preserve the image's
application command as a separate optional workload definition; it must not replace
sandboxd or execute automatically merely because an image was inspected or pulled.
The ordinary development profile starts a small init plus sandboxd; running an
image application is an explicit start policy. Runtime assets must be independent
of the image's libc, for example static binaries for the selected architecture,
or declare an ABI checked before startup. Never resolve missing runtime libraries
by exposing host library directories. All preparation commands execute inside a
sandbox with the selected privilege policy, never through a host shell.

### Files before start

File preparation has three distinct kinds:

- **User seed files:** checkout contents, supplied inputs and other persistent
  initial files written to the new upper. They become user state.
- **Ordinary managed files:** a versioned, immutable lower tree, reconstructed at
  every mount. User copy-up and whiteout semantics apply, so these are not a way
  to guarantee an always-present runtime binary.
- **Reserved runtime assets:** read-only OCI mounts at controlled paths such as
  `/opt/bruh`, plus ephemeral configuration/identity under `/run/bruh`. These are
  outside the user checkpoint and cannot be replaced by lower-layer precedence.

Preparation declares destination, content/source identity, mode and UID/GID.
Reject overlapping reserved destinations, traversal and symlink escapes using
root-relative, no-follow filesystem operations. Never expose arbitrary host paths
or permit caller-supplied host hooks through an injection descriptor. A runtime
mount may hide user files beneath it; it does not erase those files from an upper.

Do not write credentials into the upper. Ephemeral secret injection prevents
accidental checkpointing of the mount source, not a workload copying a readable
secret elsewhere. User checkpoints and their backups must be treated as sensitive.

The OS base and ordinary managed lower identities are pinned by each checkpoint.
Compatible runtime assets can be freshly injected on a filesystem-only restart;
the selected version is recorded for diagnostics. Changing ordinary lowers is an
explicit future rebase/migration, not an implicit effect of start. Memory restore,
if added, has stricter asset/runtime/filesystem compatibility requirements.

## 3. Runtime ownership and execution

`bruh-compute-runsc` is the controller-side provider. `bruh-runsc-hostd` is a small,
long-lived host service that owns:

- The authoritative sandbox/checkpoint catalog and operation journal.
- Btrfs objects, image caches, OverlayFS mounts and reserved asset sources.
- OCI bundle generation, runsc/sentry/gofer processes, cgroups and networking.
- Execution admission, access leases, archive transfers and recovery.

The initial deployment uses a supervised, privileged Linux service and a private
Unix control socket. Authorization uses socket permissions and peer identity;
access to the control API is administrative authority. The guest receives neither
the socket nor credentials. The host generates an allowlisted OCI spec; it does
not accept arbitrary host namespace paths, hooks, mounts or runsc flags from a
sandbox or model. Rootless operation is not an initial requirement.

The service owns long-lived runtimes; frontend process scopes own only their
client/bridge helpers. Closing a session disconnects its execution connections,
mounts and forwards, but does not implicitly delete, suspend or kill provider
infrastructure. This is the same separation as a daemon-managed Docker sandbox,
not an exception allowing an unowned frontend child to escape teardown.

Host-service supervision must contain and reap its runtime process tree, including
runsc descendants and delegated sandbox cgroups. Service shutdown is bounded;
a crash may lose resident execution, never silently claim a durable suspension.
After restart, reconcile processes, mounts and stored intent before accepting
work. Filesystem recovery does not imply memory recovery or automatic job replay.

### Existing compute protocol

Keep `sandboxd` inside the sandbox. A service-authorized `runsc exec` launches
`bruh-sandboxd connect` and bridges the existing bounded protobuf protocol over
stdin/stdout. No host execution socket is mounted in the guest and no guest TCP
listener is required for file/command tools.

Prefer operation-scoped execution bridges: one admission lease spans a complete
command or file operation, including all its chunks. Admission occurs at the host
service, before starting the bridge, against the exact sandbox incarnation. No
client receives an unrestricted runsc control channel. Existing command heartbeat,
cancellation and EOF cleanup remain in force; runtime checkpointing does not make
those tool jobs reconnectable.

A logical `Computer` handle binds to the immutable sandbox identity and saved
creation spec, not permanently to one runtime incarnation. Each new operation
atomically obtains the current running incarnation at host admission. This lets
an already active catalog entry work after an explicit suspend/start without a
configuration rewrite or a no-op reconnect. An operation already admitted to an
old incarnation is never rebound or replayed; an interrupted operation fails.
Catalog-generation revocation still applies, and a suspended/fenced sandbox
rejects new operations rather than implicitly starting. All controllers follow
the same rule.

Bridge teardown must account for server-side cleanup, not infer that every command
has drained merely because a client socket closed. Before pause/capture, require
an authenticated sandboxd drain acknowledgement in addition to host-side admission
closure; extend the daemon's administrative surface if necessary. Its in-memory
fence alone is not the durable authority. A restarted daemon cannot reopen an
incarnation while host recovery still holds it fenced.

The default profile drops unnecessary capabilities, enables no-new-privileges and
uses bounded memory/PID resources. Network access is an explicit provider policy;
initially support no network or an operator-approved isolated egress setup. Do not
fall back to host networking or relax isolation to make an image work. Forwarding
and host mounts require separate access brokers before being advertised.

## 4. Stable states and in-flight transitions

Do not encode every combination in one enormous sandbox enum. Track execution,
checkpoint residency and an optional current operation separately.

### Execution

| State | Contract |
|---|---|
| `running` | Live runtime, ready for admitted work; idle runtimes may stay hot. |
| `paused` | Runtime frozen, RAM retained, admission closed; no CPU progress promised. |
| `suspended` | No live runtime or merged mount; a committed checkpoint is selected. |
| `deleted` | Tombstoned identity, no owned live runtime; reclamation is tracked. |

A suspended sandbox records its kind: `filesystem` or, in a future capability,
`memory`. Filesystem suspension stops processes and later cold-starts them. Memory
suspension promises process restoration only under its advertised compatibility
contract. Never silently fall back from memory suspension to filesystem-only.

`creating` and partially recovered resources are reported as pending operations,
not as a healthy `running` state. Externally observed disappearance or uncertainty
is reported as unavailable/recovery-required, with last committed state retained;
a missing process is not evidence that a checkpoint exists.

### Residency

Residency belongs to a particular **sealed checkpoint generation**:

| Residency | Contract |
|---|---|
| `local` | Verified checkpoint exists on this compute host's Btrfs pool. |
| `local_remote` | That exact checkpoint is also committed in the object store. |
| `remote` | Verified remote checkpoint exists; no local copy is claimed. |

A running or paused sandbox must have a local working set. Its mutable head may
have diverged from the last uploaded checkpoint. Report the checkpoint ID and
remote generation explicitly; an old backup must not imply that current live
writes are remotely durable. Local always means the compute host, not the machine
hosting a controller that happens to connect to it.

```text
running / local working set
    | pause                         | suspend(kind=filesystem)
    v                               v
paused / resident RAM       suspended / local checkpoint
    | start                         | archive
    +-----> running                 v
                            suspended / local_remote
                                    | evict
                                    v
                            suspended / remote
                                    | hydrate
                                    v
                            suspended / local_remote
                                    | start
                                    v
                            running / new local working set
```

There is no automatic idle timeout in the first implementation. Hot runtime,
local retention, remote durability and local eviction are separate policy choices.

### Operations

These are proposed lifecycle semantics, not currently implemented tool actions:

| Operation | Preconditions and result |
|---|---|
| `create` | Reserve identity, resolve base, prepare upper, mount, start init/sandboxd; target remains logically disconnected. |
| `pause` | Running and quiescent; fence admission, drain, freeze runtime, retain RAM and local mounts. |
| `start` | Thaw paused runtime, or cold-start a filesystem-suspended sandbox with a local checkpoint; does not provision a replacement identity. |
| `suspend(kind=filesystem)` | Running/paused and quiescent; explicit process shutdown, unmount, seal user checkpoint, release runtime resources. |
| `snapshot` | Initially requires suspended/local state; create a named immutable reference to the sealed user generation, without changing the source. |
| `create_from_snapshot` | Reserve/pin the source first, obtain it locally, clone upper, reconstruct managed mounts, create a distinct sandbox. |
| `archive(checkpoint)` | Upload a sealed local checkpoint; retain local data. Does not require the source sandbox to exist or be suspended. |
| `evict(checkpoint)` | Exact generation and dependencies verified remotely; no operation or runtime requires that local replica. Remove only its reclaimable local copies, never a live working set. |
| `hydrate(checkpoint)` | Restore a remote generation to verified local storage; do not start or activate any sandbox. |
| `delete` | Explicitly destructive; fence access, terminate runtime and reclaim only owned resources under reference/retention rules. |

Storage operations target checkpoint IDs, not source computer names. A named
snapshot remains inspectable, archivable and hydratable after its source sandbox
is deleted. Their authority is the provider/host scope, not a connection to the
source runtime. For a suspended sandbox, these operations act on its selected
checkpoint; only that generation's residency changes.

`start` does not hydrate implicitly. The caller can observe and request both steps;
we can add an explicit compound wake operation later without changing `connect`.
`connect` and `disconnect` remain catalog activation, not power state or residency.
They do not provision, wake or delete infrastructure. Unavailable targets fail,
never fall back to local execution. Initial memory-suspended starts are unsupported.

Pause/suspend return busy for accepted bruh operations and access leases. They do
not implicitly cancel commands to make the sandbox idle. Once the caller has
explicitly selected filesystem suspension, service/application shutdown is
bounded, followed by runtime teardown; this can stop idle background services and
is not an application transaction checkpoint. A forced stop is surfaced as such.

Live capture is deferred. The initial provider advertises
`snapshot_connected: false` and requires all operation/access leases released for
capture. Exporting an already sealed generation can run independently of a newer
live working set; this is not connected capture or a backup of its latest writes.

## 5. Durable transitions, admission and recovery

The host catalog, not controller config, is authoritative. Use a transactional
local store with durable commits, such as SQLite. Persist resolved creation specs,
checkpoint manifests/references, runtime incarnation/epoch, current operation and
its phases. Keep filesystem identities distinct from logical IDs; Btrfs receive
may assign a different local UUID while preserving received-source identity.

Every mutation carries:

- Immutable sandbox/checkpoint identity, not an unvalidated host path.
- An operation UUID, distinct from the sandbox's creation request UUID.
- Expected catalog revision/incarnation or selected checkpoint generation.
- A frozen intent and phase, including acquired dependency pins.

Before submission, the controller records its operation UUID and frozen intent
in a durable compute-operation journal, separate from the frozen creation spec.
The host stores accepted operations by UUID and provides an operation lookup, not
just a single last-operation slot on inspect. Reusing an ID with the same intent
returns its recorded disposition; different arguments fail. A historical completion
includes its result identity/revision and is not presented as current observed
`Instance` state; inspect separately reports the present state.

A caller timeout, cancellation or lost reply does not prove rollback. Once accepted,
a host mutation continues to a safe terminal or recovery-required phase even if
the client disconnects; cancelling the waiting tool only detaches that wait.
Explicit infrastructure-operation cancellation is not an initial feature. Retrying
queries the recorded operation before another mutation. Compact terminal records
retain deduplication identity and intent even after detailed phase logs are pruned.
A stale caller cannot release a newer incarnation's fence.

Admission and lifecycle mutation share one host-side authority for every controller
and config file. Persist intent and close admission before destructive steps;
on recovery reconstruct closed admission before serving any execution. Do not
expire a fence just because a controller lease elapsed while a host operation may
still be in flight. Runtime generations prevent an old bridge from attaching to
a newly started incarnation.

### Creation reservations

Creation needs a host reservation before the controller persists a clone origin:

1. Journal a target creation request UUID and separate prepare/commit operation
   UUIDs locally before submitting either phase.
2. Ask the host to prepare the resolved creation spec. It durably reserves that
   target identity and pins the source checkpoint/base before returning a token.
   This may prepare immutable supporting resources, but starts no runtime.
3. Persist the frozen resolved spec and reservation token in controller config.
4. Commit provisioning against that same host reservation using the journaled
   commit-operation UUID. Retries recover it; prepare and commit have distinct
   recorded dispositions.

This closes the gap where a saved failed clone would otherwise be invisible to
another controller deleting its source. Cancellation before or after config save
leaves an inspectable host reservation, not an unprotected source reference.
Reservations do not silently expire: explicit target deletion/abandonment releases
the pins and permanently invalidates that target creation identity. Automatic GC
can remove unreferenced staging resources, not guess that a durable reservation
has no saved controller record. A config-save error is not proof that no record
was saved: rename can become visible before a parent-directory fsync fails. Before
failure cleanup abandons a reservation, settle any in-flight writer and verify
under the config lock that its exact saved record is absent or has been durably
removed. If the save/removal outcome is uncertain, retain the host pin. Deliberate
user-requested abandonment is a separate destructive action. Recover a lost
acknowledgement using the journaled IDs.

### Filesystem suspension

1. Persist intent and close execution/access admission for this incarnation.
2. Refuse busy or await an explicitly bounded, quiescent drain; no silent command
   cancellation. For a paused source, first validate its retained pause-time
   quiescence proof, then thaw behind the closed fence so sandboxd can acknowledge
   cleanup and init can shut down. Require daemon-side drain acknowledgement
   before proceeding. Thawing here is not a return to accepting work.
3. Stop the runtime, reap descendants and release runtime-side filesystem access.
4. Unmount the host overlay. If it remains busy, preserve recovery state; do not
   snapshot the lower and pretend the user writes were captured.
5. Clean scratch only after unmount, sync the user filesystem, create a read-only
   Btrfs snapshot and durably publish its manifest/catalog reference.
6. Commit `suspended(kind=filesystem)` only when that generation is recoverable.
   Release the obsolete working-set reference after commit; track its cleanup so
   suspension or later eviction does not leak an unneeded writable copy.

If a crash occurs after runtime stop but before checkpoint commit, the working
upper is retained and reconciled. It is not reported as a successful suspension.
An operation that cannot safely finish or roll back stays fenced and inspectable.

User application consistency requires application cooperation. A filesystem
checkpoint is at best filesystem/crash-consistent unless writers were quiesced at
an application-defined point. Btrfs is neither process isolation nor a backup
against losing the local device.

## 6. Checkpoint manifests, S3 and hydration

A versioned checkpoint manifest contains at least:

- Provider/host scope, sealed generation ID and source sandbox/capture identity.
- Base image digest/platform and materialization profile identity.
- Ordinary managed file-layer identities and runtime-asset compatibility policy.
- User checkpoint payload format, OverlayFS feature profile and ownership mapping.
- Resolved startup/resource/network policy needed for a filesystem-only restart.
- Payload sizes/checksums and, if remote, object identities and encryption metadata.
- Capture kind, consistency classification and creation timestamp.

It contains no controller, registry, object-store or execution credentials.
Secret-valued startup inputs use references to fresh host-managed injection, not
serialized secret values. Checkpoint IDs remain immutable as local/remote
locations change. New checkpoint
names do not overwrite previous captures; existing name/source idempotency rules
remain in force. Snapshot identity is not an S3 pathname or a mutable Btrfs path.

### Checkpoint identity

A sealed generation identifies immutable user payload plus its dependency manifest.
Names and checkpoint-record IDs are not part of that generation's payload identity;
record descriptors reference the generation manifest. A checkpoint/snapshot record
has a separate immutable ID and may point at a shared sealed generation. `snapshot(name)` creates a named record; the suspended
sandbox also holds an explicit reference to its selected generation. Repeating a
name/source returns the original record, not a new capture. Sharing payload does
not merge the names, provenance or ownership of those records.

Residency and transfer operations address the referenced generation. Listing and
inspecting snapshots expose that status even if their source no longer exists.
`delete_snapshot` explicitly drops the named record/reference; when the final
owner/operation reference is released, it authorizes reclamation of both local and
remote payload copies under the retention policy. Eviction only removes a local
replica and never deletes the logical record or its remote copy. A sandbox's
selected generation cannot disappear while it still owns a reference. Clone
reservations and saved clone origins pin the selected named record as well as its
generation; `delete_snapshot` returns busy while those record-level references
exist, rather than delete the name merely because payload bytes remain pinned.

### Archive

Start with **full `btrfs send` streams from read-only user checkpoints**. Store only
the user subvolume payload; managed dependencies are references, not duplicated
inside every sandbox archive. Compression/encryption and stream versions are
explicit in the manifest. A multipart ETag is not an end-to-end content checksum.

1. Pin the checkpoint and dependencies; reserve space and transfer resources.
2. Export/upload to immutable, operation-owned keys. Record multipart progress.
3. Verify stored length and end-to-end checksum under the configured durability
   policy, then publish the immutable remote manifest last.
4. Commit verified remote residency in the catalog for that exact generation.
5. Leave the local checkpoint replicas and existing owner references intact;
   archive does not introduce a permanent pin on an obsolete writable workset.

Interrupted uploads can be resumed or abandoned and garbage-collected. They never
establish remote residency. If remote commit succeeds but the local catalog update
is lost, recovery finds the operation-owned manifest instead of blindly exporting
another capture. Credentials and encryption keys are host-side only.

Before eviction, the full dependency closure must be recoverable: user stream,
manifest, exact base blobs and ordinary managed layers. Pin/mirror managed images
once in a shared artifact store if registry retention is not guaranteed. If the
last usable base is only local, do not evict it on the assumption that a tag will
still resolve later. A checkpoint does not duplicate managed bytes, but it still
needs their retention policy.

### Evict and hydrate

Eviction is a separate, revision-checked checkpoint operation. It requires verified
remote state for the exact generation, no lease requiring its local replica and
no conflicting clone/export operation. It does not require the source sandbox to
exist. A running sandbox's private working set is never an eviction target. A
suspended source can become remote-only only after its obsolete stopped workset
has been retired and all generation-owned local copies are removed.

Other independently referenced generations/working sets may retain shared extents;
deleting a local checkpoint does not promise physical reclamation of those bytes.
Replica pins distinguish temporary need for local bytes from logical references
that can be satisfied by the retained remote checkpoint.

Hydration downloads into isolated staging, validates manifest and payload, receives
the full stream into a dedicated service-controlled Btrfs location, verifies the
result and publishes local residency. Keep the received checkpoint read-only;
create a separate writable clone when starting. Never receive directly over a live
upper or publish a partially received subvolume.

Receive only authenticated, provider-produced archives. A user-supplied arbitrary
send stream is not a safe import format for a privileged receiver. Protect stream
and manifest integrity, object-store access and backups. Hashes alone do not prove
provenance if an attacker can replace both the payload and manifest.

S3 is archive storage, not a live root filesystem. There is no FUSE mount or
on-demand remote block access in this proposal. Full receive is required before
start. Incremental sends are deferred because parent/clone-source dependencies
would become additional retention and garbage-collection obligations.

### References and deletion

The host catalog pins base assets and checkpoints for active sandboxes, named
snapshots, pending creation reservations, hydration/export operations and suspended
identities. The reservation handshake acquires pins **before** a clone origin is
saved or a runtime is provisioned, including failed/cancelled creates.
Controller-local saved-origin checks remain useful but are not the cross-controller
deletion authority.

Deleting a sandbox releases its selected-generation/workset references, not its
independently named snapshots. `delete_snapshot` is explicit remote-deletion
intent as well as removal of the named reference; payload GC waits for all other
references and retention holds. Partial deletion stays retryable and visible;
never report success while forgetting still-owned resources.

Sandbox, checkpoint and operation identities are never reused within a stable
host-service identity. Retain compact tombstones/deduplication records indefinitely
within that scope, even if detailed logs and payloads are removed. An arbitrarily
late create retry cannot recreate a deleted sandbox. Irrecoverable catalog loss
requires a new host-service identity; old frozen specs must reject that host, not
automatically retarget to a fresh catalog. GC removes only unreferenced,
identity-checked provider objects, never arbitrary paths or bucket prefixes.

## 7. Provider and tool seam

Keep runtime/storage implementation in `bruh-compute-runsc`. Do not add Btrfs or
OverlayFS choices to Docker's `Filesystem` enum, expose provider commands as core
tools, or put S3 keys/subvolume IDs into generic lifecycle enums.

Proposed integration:

- Add a `runsc` backend variant to configured providers and frozen sandbox creation
  specs, preserving existing Docker/Substrate serialization and retry behavior.
  Save host-service identity/endpoint, resolved base/profile/assets, resource and
  network selections; changing a template does not retarget existing sandboxes.
- Add independent optional provider capabilities and methods for `pause`, `start`,
  `suspend`, `archive`, `evict` and `hydrate`. Unsupported defaults keep existing
  providers working. Filesystem and memory suspension are separate capabilities.
- Add a small mutation context for operation ID and expected revision/generation.
  Contextual dispatch must cover existing create/delete and snapshot mutations as
  well as new lifecycle methods; the current context-free signatures alone cannot
  provide these guarantees. Legacy adapters may delegate to existing providers
  without claiming durable host mutation support. Add host-operation lookup and
  controller-side journal persistence so uncertain submissions remain queryable.
- Add a preparation/reservation hook for runsc creation before saving the frozen
  origin, then commit provisioning afterward. Preserve the legacy creation path
  for providers without durable reservations; do not invent cross-controller pins
  around an old `create_from_snapshot` call.
- Add optional structured lifecycle observations to `Instance`, preserving the
  existing provider state string and opaque `filesystem` description. Extend
  snapshot inventory and add optional `inspect_snapshot` for per-record generation,
  residency/revision and transfer status, independent of the source instance.
- Keep lifecycle results provider-neutral: execution state, suspension kind,
  current checkpoint/residency, incarnation/revision and operation progress.
  Do not persist changing observations into the frozen configuration record.
- Extend the constant `compute` action surface deliberately; capabilities remain
  discovery data, not dynamically generated schemas. Surface busy, unsupported,
  incompatible-base and recovery-required outcomes as ordinary tool results.
- Retain existing immutable snapshot/list/clone/delete semantics through contextual
  counterparts and prepared-origin persistence. Archive/evict/hydrate take an
  immutable checkpoint ID in provider scope, not a source computer. Locations and
  archive availability do not change snapshot IDs.

Proposed configuration shape, illustrative rather than an implemented schema:

```yaml
computer_providers:
  workstation:
    runsc:
      endpoint: unix:///run/bruh-runsc-hostd/control.sock
      image: registry.example/dev/python:stable
      platform: linux/amd64
      memory_bytes: 8589934592
      cpu_millis: 4000
      network_policy: none
      managed_profile: development-v1
      archive_store: development-archive
```

Pool paths, bucket endpoint/prefix, credentials, trust policy, supported runsc build
and allowed profiles are configured on the host service, not model-writable
connection arguments. S3-compatible endpoints use TLS verification; no implicit
public bucket, credential forwarding or cleartext fallback.

`provider_check` probes the actual compute host: Btrfs and OverlayFS support and
profile, runsc build/platform compatibility, namespace/cgroup/resource limits,
asset ABI, free-space headroom and optional archive-store access. Capability
support is not a claim of current health. Mount and forward capabilities remain
unsupported until implemented, not routed through Docker or controller-local paths.

## 8. Memory suspension is a later, distinct contract

A future `suspend(kind=memory)` must coordinate gVisor's process checkpoint with
the matching user filesystem generation while admission is fenced. No guest or
host writer may advance between the saved process state and filesystem point.
The saved runtime must remain stopped until that pair is committed or recovery
has established a safe result. Reinjecting arbitrary new managed files on memory
restore is not allowed.

Pin the supported runsc build/checkpoint format, CPU/platform requirements,
filesystem profile, managed asset identities, resource shape and relevant runtime
configuration. Fresh instance identity/credentials must not accidentally inherit
a source's admission lock. External socket continuity, clocks and application
reconnection behavior require an explicit compatibility contract and live tests.

Do not confuse gVisor's own `fscheckpoint` with our host Btrfs checkpoint: its
documented filesystem-snapshot path requires gVisor's writable tmpfs overlay,
which this provider deliberately disables. Memory checkpoint/restore with the
selected host-filesystem mode must be separately demonstrated before advertising
it. A successful disk-only checkpoint must never be presented as process resume.

## 9. Resource limits and failure reporting

Bound resident sandboxes, memory/PIDs/CPU, local data and metadata consumption,
checkpoint counts, archive concurrency, staging space, transfer deadlines and
retention. Choose and test a Btrfs quota strategy; do not equate exclusive bytes
with a sandbox's worst-case future consumption. Maintain pool headroom, enforce
allocation limits and reject new work/builds under pressure. Native guest writes
still need quota/ENOSPC behavior; monitoring free space alone cannot prevent
exhaustion. Prefer a dedicated pool rather than assuming subvolumes isolate a
host-wide storage failure.

Provider errors name the failed phase and retained recoverable identity. Disk full,
base unavailable, S3 unavailable and incompatible checkpoint are different from
unsupported operations. A partially uploaded checkpoint does not make eviction
safe. A missing local runtime does not make its former tool operations successful.
No failed exec or write is automatically replayed during reconnect or recovery.

## 10. Verification and rollout

Ordinary tests use fake host adapters and recorded protocol/object-store fixtures;
no network, root, Btrfs device, runsc or live S3 is required for `cargo test`.

Required offline coverage:

- Transition/precondition tables, independent capabilities, busy outcomes and
  activation versus execution state. Invariants reject remote-only running state.
- Every operation phase interrupted before/after its external side effect, including
  a lost successful reply; reconciliation neither duplicates work nor drops state.
- Multiple controllers, stale incarnation/revision tokens, fenced admission,
  daemon restart, abandoned operations and pending clone reference protection.
  Interrupt before/after reservation, config save and provisioning; no saved
  failed origin loses its host pin. Late retries after deletion cannot recreate IDs.
- Historical operation lookup after newer mutations, client cancellation after
  host acceptance and compacted deduplication records. Existing logical computer
  handles admit fresh work after explicit start but never replay an old operation.
- Named checkpoint storage operations after source deletion, shared-generation
  reference release, and old-workset retirement before remote-only residency.
- Image config/whiteout processing fixtures, digest/platform pinning, safe injection,
  reserved-path conflicts and no host execution of image/setup commands.
- Manifest/version validation, generation-specific residency, checksum failure,
  incomplete multipart upload, remote-manifest success before local commit,
  failed receive and refusal to evict the last usable dependency closure.
- Config round trips and existing-provider behavior with all new options absent.

A separate, explicit live suite runs only on a disposable Btrfs pool and isolated
host-service instance. It must demonstrate:

- Two sandboxes share an immutable image but cannot observe each other's writes.
- Copy-up, deletion/whiteout, rename, hard links, xattrs and ownership survive
  checkpoint/clone and full send/receive to a differently materialized base path.
- Fresh managed mounts appear on restart and their source bytes/secrets are absent
  from user checkpoints; deliberately copied guest secrets remain ordinary data.
- The chosen OverlayFS profile actually survives hydration and base reconstruction,
  including directory rename behavior and lower-identity checks.
- Real file/command leases block pause/suspend, bridge teardown drains correctly,
  pause/start preserves resident processes, filesystem suspend/start does not.
- Frontend exit leaves provider infrastructure hot but cancels its tool operations;
  host-service crash/restart leaves no unowned runtime and no false suspension.
- Full upload, verified eviction and hydration work against a private S3-compatible
  test store; failures at each boundary retain a recoverable copy and references.
- Configured cgroup/network restrictions are enforced; the guest cannot access the
  host control socket, object-store credentials, managed cache or storage devices.

Measure create/start/fork latency, upper growth from copy-up, Btrfs metadata and
space retention, overlay/directfs workload overhead, export/receive throughput and
reclamation latency. Do not infer performance from the word copy-on-write.

Roll out in slices:

1. Host service, safe OCI base resolution, prepared files, local runsc execution and
   identity-safe create/inspect/delete. No archive or live-checkpoint claims.
2. Durable local lifecycle, pause/start, explicit filesystem suspension and immutable
   user checkpoints/clones. Update the neutral specs and provider README first.
3. Full-stream archive, verified hydration, reference-aware local eviction and GC.
4. Only after separate validation: memory suspension, live snapshots, incremental
   transfers, remote brokers and automatic hot/warm/cold policies.

Each slice advertises only implemented capabilities. This RFC does not change
existing provider defaults or install a new privileged service on acceptance.

## Open questions

- Which pinned runsc/kernel/Btrfs profile is the first supported matrix, and does
  disabling lower-identity-dependent OverlayFS features meet workload needs?
- Which OCI fetch/unpack implementation provides the required safety, verification,
  root ownership behavior and cache integration with the smallest trusted surface?
- What exact sandboxd drain handshake is needed to prove that an operation-scoped
  bridge has completed server-side cleanup before freezing execution?
- Which quota/accounting mechanism gives useful per-sandbox limits without making
  snapshot-heavy workloads prohibitively expensive?
- Which image application-start policy and unprivileged-user override should the
  development profile expose without surprising existing image users?
- Which remote checksum/encryption/retention guarantees are required before local
  eviction, and how are shared managed image mirrors retained?

## References

- [gVisor OCI quick start](https://gvisor.dev/docs/user_guide/quick_start/oci/).
- [gVisor filesystem, overlays and directfs](https://gvisor.dev/docs/user_guide/filesystem/).
- [gVisor filesystem snapshots](https://gvisor.dev/docs/user_guide/fs_snapshot/).
- [gVisor checkpoint/restore](https://gvisor.dev/docs/user_guide/checkpoint_restore/).
- [Linux OverlayFS: copy-up, metadata and layer sharing](https://www.kernel.org/doc/html/latest/filesystems/overlayfs.html).
- [Btrfs send](https://btrfs.readthedocs.io/en/latest/btrfs-send.html) and
  [receive](https://btrfs.readthedocs.io/en/latest/btrfs-receive.html).
- [OCI runtime configuration](https://github.com/opencontainers/runtime-spec/blob/main/config.md)
  and [OCI image specification](https://github.com/opencontainers/image-spec).
