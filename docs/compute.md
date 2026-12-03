# Docker compute

bruh stays on the controller. The sandbox runs only an init and `bruh-sandbox-guestd`,
with Rust/C/C++ build tools, Git, Python and OpenSSH (client, server and SFTP) in
the development base image. OpenSSH is installed but not started or configured
for access: no SSH port is exposed, no authorized key is injected, and no SSH host
keys are baked into the image. Workspace mounts and TCP forwards use the
authenticated Docker connection, not a second SSH server in the sandbox.

The base also includes `curl`, `wget`, `jq`, `rg`, `fd` (`fdfind`), `less`, `file`,
`rsync`, ZIP/XZ/bzip2 tools, `patch`, `ps`/`top`, `pgrep`/`pkill`, `pstree`, `lsof`,
`ip`/`ss`, `ping`, `dig`/`nslookup`, `nc`, and Python pip/venv. Use a virtualenv for
Python packages; Debian's system Python remains externally managed.

Ordinary workloads run as **UID/GID 1000**, with all capabilities dropped and
`no-new-privileges`. Privileged/DinD providers are an explicit exception (below). Docker containers share the host kernel, so container root is
not automatically harmless. Install system dependencies in a derived image at build
time, then restore `USER 1000:1000`; do not rely on passwordless sudo. Neither this
image update nor a container restart upgrades already-created containers.

## Choose gVisor or a real-kernel microVM

For a local `sandbox_host` provider, runtime choice is per computer, not a global
switch. Keep `gvisor` for a light, fast development environment. Choose an offered
`firecracker` microVM when you need a real Linux kernel for Kubernetes, kernel
features or heavier work that needs VM semantics. CPU and memory are separate
limits; a runtime choice does not grant unlimited resources.

```ts
// Passive discovery; unavailable hosts report unknown offers, not invented support.
return await compute.providers({});
```

```ts
// `local` must be a configured sandbox_host provider whose host offers firecracker.
return await compute.create({
  computer: 'large', provider: 'local', runtime: 'firecracker',
  cpu_millis: 4000, memory_bytes: 8589934592
});
```

Provider templates accept `sandbox_host.runtime: gvisor|firecracker`; omitted
compute configuration means explicit `gvisor`. The selected runtime is frozen at
reservation, and retries cannot switch an existing computer. `compute.list({})`
shows saved selections and current provider `runtime_offers`; `compute.providers`
reports advertised `runtimes` and a diagnostic if discovery fails. There is no
fallback when a requested runtime is not offered. Docker/Substrate providers do
not accept this sandbox-host runtime override.

For direct CLI work, without an agent:

```sh
bruh sandbox host
bruh sandbox create --name large --image debian:13 --runtime firecracker --cpu 4000 --memory 8G
```

The standalone CLI uses the host's advertised default when `--runtime` is omitted.
To move a gVisor workspace to a real-kernel environment, snapshot it and create a
new computer with that immutable snapshot ID and `runtime: 'firecracker'`.
Firecracker snapshots cannot be downgraded to gVisor. Cold starts always retain
the reserved runtime. See the [sandbox-host provider guide](../crates/compute-sandbox/README.md)
for configuration and the [sandbox CLI guide](../crates/sandbox-cli/README.md)
for direct commands.

## Overbooking and burst

On a `sandbox_host` whose operator has enabled a bounded resource pool,
`compute.providers({})` advertises `resource_requests: true`. It also reports
`resource_pool` budgets, active baseline/cap sums, and the host's memory floor.
Discovery is passive; unreachable support stays unknown rather than assuming a
guarantee. Docker and Substrate reject these baseline request options.

```ts
return await compute.create({
  computer: 'burst', provider: 'local',
  cpu_millis: 4000, memory_bytes: 4294967296,
  cpu_request_millis: 500, memory_request_bytes: 536870912
});
```

Here the sandbox can burst toward four CPUs and 4 GiB when capacity is available,
while its admission baseline is 500 millicpu and 512 MiB. CPU requests determine
relative shares under contention, not dedicated cores. Memory is allocated on
demand up to its hard cap; a request is admission accounting and best-effort
reclaim protection, not guaranteed resident RAM. Overbooking does not promise
simultaneous capacity for every cap or disable pool OOM containment.

Requests must be positive and no greater than their effective caps. Provider
configuration accepts the same fields under `sandbox_host`. Omit requests to
default them to caps; warm-memory clones instead inherit their source baselines.
All effective resources are frozen for retries and warm clones, including
requests. This is a conservative warm-clone policy, not a physical VM limitation.
Filesystem-only clones may choose new requests/caps. `compute.list` and inspection
retain observed effective values, never replace them with new provider defaults.

For the standalone CLI, the CPU request is in millicpu and the memory request uses
the same size units as `--memory`:

```sh
bruh sandbox host
bruh sandbox create --name burst --cpu 4000 --cpu-request 500 --memory 4G --memory-request 512M
```

Explicit requests require advertised host support; neither interface silently
ignores them or changes runtimes to obtain support. See the [sandbox-host
provider guide](../crates/compute-sandbox/README.md) for admission and lifecycle
behavior and the [host guide](../crates/sandbox-hostd/README.md) for operator pool
configuration, containment, and runtime-specific reclamation limits.

## Prepare Docker

Use a dedicated Docker context. For a remote host, prefer SSH over Tailscale to
exposing the daemon on TCP:

```sshconfig
Host compute-docker-host
    HostName <docker-host-ip>
    User <docker-user>
    IdentityFile ~/.ssh/<key>
    IdentitiesOnly yes
    BatchMode yes
    StrictHostKeyChecking yes
    ForwardAgent no
    ConnectTimeout 10
```

Verify/install the host key independently. The remote user needs access to Docker's
Unix socket; that access is effectively root-equivalent on a rootful Docker host.
A dedicated authorized key can be constrained with `restrict` and the forced
command `/usr/bin/docker system dial-stdio`; optionally restrict its source to
appropriate Tailscale addresses. Do not mount the Docker socket into sandboxes.

```sh
docker context create docker-host --docker host=ssh://compute-docker-host
docker --context docker-host version
just sandbox-image docker-host
```

Later examples use a context named `bruh-docker-host`, created the same way with
an SSH alias pinned to the host's Tailscale IPv4 address. An SSH context is also
useful for exercising the remote transport against a local Docker host. No unauthenticated
Docker port is opened. Controller SSH configuration governs authentication; bruh
does not inject automatic host-key acceptance or a permissive SSH configuration.

## Configure a provider through the agent

Ask bruh on the controller: **“Add docker-host as a Docker provider using SSH
host compute-docker-host.”** The host is interpreted on the controller, not on
an active sandbox. Computer management is the top-level `compute` namespace inside
`script`, not a direct tool:

```ts
return await compute.provider_add({
  provider: 'docker-host', host: 'compute-docker-host'
});
```

The JSON examples below describe the operations. Invoke `compute.<action>(args)`
inside `script`, omitting the `action` field from `args`. For example,
`{"action":"providers"}` becomes `await compute.providers({})`.

```json
{"action":"provider_add","provider":"docker-host","host":"compute-docker-host"}
{"action":"provider_check","provider":"docker-host"}
{"action":"providers"}
```

Or adopt a Docker context already configured on the controller:

```json
{"action":"provider_add","provider":"docker-host","context":"bruh-docker-host"}
```

`host` and `context` are mutually exclusive. An optional `image` selects an image
already present on the Docker host. Adding a provider checks access and saves its
template; it does not create a sandbox. With `host`, bruh creates a managed,
deterministically named Docker context without changing your default context.

Setup returns `check.status` (`ready` or `blocked`), `check.stage`, diagnostics and
`check.next_steps`, plus whether the provider is saved. When blocked, the agent
can use host tools to fix SSH configuration/authorization or build the image,
then retry the same call. A context created before a later failed check is retained
and reused on retry. A new provider is saved only when checks pass. Reusing an
existing provider name with different settings is rejected, not a silent update.

SSH access uses the controller's existing configuration/agent. Configure the alias
with `BatchMode yes`, `StrictHostKeyChecking yes`, and `ForwardAgent no`; setup
checks the effective policy before probing. Host-key trust, key installation and
Docker permission changes are explicit, user-authorized host-tool work—not hidden
setup side effects. No private key or forwarded agent enters a sandbox.

The image must declare `dev.bruh.compute.protocol=2` (GuestService), as the
current Dockerfile does. Rebuild older development images with `just
sandbox-image <context>` rather than merely relabeling them. This metadata check
is passive; `attach` then checks the container's label and that its guest
answers GuestService (`GetGuest`). Setup never pulls images implicitly.

```json
{"action":"provider_remove","provider":"docker-host"}
```

Removal refuses while saved sandboxes reference the provider. It removes only the
template: Docker contexts, SSH keys/configuration and remote resources are retained.
A provider may also be configured manually in `~/.bruh/config.yaml`, including
storage policy and resource limits:

```yaml
computer_providers:
  docker-host:
    docker:
      context: bruh-docker-host
      image: bruh-sandbox:dev
      filesystem:
        type: volume
      # Optional resource limits (otherwise no CPU/memory quota):
      # cpu_millis: 8000
      # memory_bytes: 17179869184
      pids_limit: 4096
```

Then use the model-facing tool:

```json
{"action":"providers"}
{"action":"create","computer":"dev","provider":"docker-host"}
{"action":"attach","computer":"dev"}
{"action":"list"}
```

From then on that agent's machine tools run in the sandbox; nothing falls back
to the controller:

```json
{"command":"cargo test"}
```

The sandbox cwd is `/workspace`. Copy/clone project files there explicitly; paths
on the controller are not silently shared. Controller startup instructions and
skills remain controller-side. Read the remote project's instructions explicitly.

Use `await compute.inspect({computer:'dev'})` inside `script` for actual provider state.
`detach` returns the agent to the controller; it does not touch infrastructure. After a
lost Docker transport, attach again; uncertain operations are never replayed automatically.
`delete` kills sandbox work,
removes the container and its owned workspace, then removes the saved record.
There is no automatic deletion on session exit or config reload.

Creation first saves a durable request identity for `dev` in
`~/.bruh/config.yaml.sandboxes.json` (bruh-owned state, not configuration).
If creation fails or is interrupted, retry the same name/provider, or delete that
name to reclaim any partial resources. Do not remove a failed record merely to
retry: that loses its recovery identity. Existing records retain the original
provider settings when templates change. A renamed/repointed Docker context is
still operator-managed connection state; do not repoint one used by live records.

## Docker-in-Docker for generators and integration tests

**Trusted workloads only.** Privileged DinD substantially weakens isolation from
the Docker host. A UID-1000 shell with access to its Docker daemon still has effective
root authority in that privileged container. Prefer a dedicated VM for hostile code.
This mode never mounts the Docker host's socket or forwards controller credentials.

Build the ordinary base, then the dedicated DinD image on the selected backend:

```sh
just sandbox-image bruh-docker-host
just sandbox-dind-image bruh-docker-host
```

Add a **new** provider template through the tool API:

```json
{"action":"provider_add","provider":"docker-host-dind","context":"bruh-docker-host","privileged":true,"dind":true}
{"action":"create","computer":"docker-dev","provider":"docker-host-dind"}
{"action":"attach","computer":"docker-dev"}
```

Context names belong to the controller; use its actual configured Docker context.
`provider_add` selects `bruh-sandbox-dind:dev` for DinD unless you override the image.
The equivalent configuration is:

```yaml
computer_providers:
  docker-host-dind:
    docker:
      context: bruh-docker-host
      image: bruh-sandbox-dind:dev
      privileged: true
      dind: true
      filesystem: {type: volume}
```

Both flags default false. `privileged` alone only changes container isolation; it
neither installs nor starts Docker. `dind` additionally requires explicit privilege
and a compatible image. Mismatches fail before provisioning. Existing providers are
not silently repointed, and existing containers/workspaces are not upgraded or moved.
Keep the original sandbox until you have explicitly migrated and verified its files.

The image bootstrap starts dockerd as root on an **internal Unix socket**, waits for
readiness, and runs `bruh-sandbox-guestd`/workloads as UID/GID 1000. No Docker TCP API or SSH daemon
is exposed. `DOCKER_HOST=unix:///var/run/docker.sock` points at the nested engine;
`TESTCONTAINERS_HOST_OVERRIDE=127.0.0.1` keeps published-port discovery inside the
sandbox. Generators can use Docker/Testcontainers to launch their temporary Postgres
there. Pulls requested by workloads require the sandbox to have registry access.

DinD requires a Linux cgroup-v2 Docker host and uses a private cgroup namespace.
Both infrastructure processes are supervised: either dying stops the sandbox;
normal stop shuts them down, rather than leaving a detached daemon. Create waits
for readiness. Startup errors retain the saved request/container for retry or
inspection (`docker --context ... logs bruh-<request-id>`), not silent recreation.

Nested images, containers and caches live in a separately labeled, owned volume.
They survive outer stop/restart and are reclaimed on explicit sandbox deletion,
including retry after partial deletion. No global Docker prune occurs.

**Snapshots leave nested Docker out.** With `filesystem: {type: image}`, a DinD
sandbox can be snapshotted and cloned like any other: the workspace, home and
everything installed in the sandbox are captured. Nested images, containers,
volumes and build cache are not — they live on the separate Docker-data volume,
which commit omits — and a clone starts with its own fresh, empty nested daemon.
Testcontainers pulls what it needs again on first use. Snapshotting pauses the
source briefly; its nested containers keep running afterwards. A DinD snapshot
only clones into a DinD sandbox.

An explicit live smoke (not part of offline tests) pulls a public Postgres image,
queries it, checks a published port, stops/restarts the sandbox, and deletes its
own containers and volumes:

```sh
cargo run -p bruh-compute-docker --example dind_smoke -- bruh-docker-host
```

## Workspace choices

Select a policy with `filesystem` on `create` (one sandbox) or `provider_add`
(a new provider's default), or in the provider configuration above. Existing
sandboxes are never converted by changing a provider template.

- **`image`**: `/workspace` in the container writable layer. Enables Docker-native
  disk snapshots and independent CoW clones. OverlayFS can copy up a whole inherited
  file on first write; use volumes instead when that cost matters for heavy writes.
- **`volume`**: default. Native host-backed storage, no FUSE or file RPC in a build's
  I/O path, survives reconnect/stop, reclaimed on explicit sandbox deletion.
- **`tmpfs`** with `size_bytes`: bounded RAM-backed scratch space, lost on stop;
  memory is charged to the container. Good for disposable builds that fit in RAM.
- **`bind`** with absolute `source`: an existing directory on the Docker host,
  writable by UID/GID 1000. **Never deleted by bruh.** Use only when intentionally
  retaining/sharing that directory, and do not bind controller secrets.

## Snapshot and clone through the tool API

```json
{"action":"create","computer":"seed","provider":"docker-host","filesystem":{"type":"image"}}
{"action":"attach","computer":"seed"}
```

Populate the sandbox using ordinary tools, quiesce application writers, and close
any workspace mounts/port forwards. Then:

```json
{"action":"snapshot","computer":"seed","snapshot":"dependencies-ready"}
{"action":"list_snapshots","provider":"docker-host"}
{"action":"create","computer":"experiment","provider":"docker-host","snapshot":"<immutable ID returned above>"}
```

No agent uses the new sandbox until it attaches. It uses the snapshot as an
immutable base with its **own writable layer**, not a shared writable workspace.
Source, snapshot and clone have independent lifetimes. Repeating a snapshot name
for the same source returns the original capture; use a new name for newer state.
Create retries retain the saved image ID, even if provider defaults have changed.

Snapshot operations are optional, independently implemented provider capabilities.
`providers` reports them (`snapshot` reflects the default storage policy); `inspect`
reports support for a particular sandbox. Unsupported operations return tool errors.
Docker supports capture only for **image-backed** sandboxes. Named volumes, bind
mounts, tmpfs and additional container mounts are rejected, not silently skipped.
Creating from a snapshot selects image storage automatically; explicitly requesting
an incompatible storage policy fails. Existing volume-backed sandboxes stay unchanged.

Docker briefly pauses a running source during capture and resumes it; stopped
sources stay stopped. This captures disk, **not RAM or running processes**, and is
not a database transaction checkpoint. A long pause can interrupt clients or expire
execution leases. The whole container filesystem is retained, including home files
and any credentials you placed there. Images stay on that Docker backend; no pull,
push, archive transfer or automatic pruning is involved.

To reclaim a snapshot after deleting sandboxes whose saved origin references it:

```json
{"action":"delete_snapshot","provider":"docker-host","snapshot":"<immutable ID returned above>"}
```

Deletion refuses saved sandbox references and Docker container references. It never
force-deletes containers or prunes unrelated images. Layers shared with other images
remain until those references are removed. Deleting a source sandbox or removing a
provider template does not delete its snapshots. Re-adding the same provider against
the same Docker context rediscovers retained snapshots.

## Mount a workspace on the controller

```json
{"action":"mount","computer":"dev","mountpoint":"/tmp/sbx1","read_only":false}
{"action":"list"}
{"action":"unmount","computer":"dev"}
```

`/tmp/sbx1` is on the computer running bruh ((e.g. a laptop)), not the Docker host.
The existing sandbox and workspace are reused. Omit `read_only` for a read-only
mount; host Git pushes/ref updates generally need `false`. SSHFS with
`contain_symlinks` support, FUSE and fusermount3 must be installed on the controller.
The tool creates a missing final directory mode 0700; existing directories must
be empty, canonical and controller-owned. It never deletes that local directory.

Bruh starts and owns SSHFS and its SFTP transport. The agent does **not** need to
construct an sshfs command, install sandbox keys or expose a port. Unsafe symlink
targets are rejected. Only run host Git/gh on trusted repository configuration,
hooks, filters and helpers; noexec is not a sandbox for a host command.

## Bulk transfer to a GCE sandbox

```json
{"action":"ssh_config","computer":"dev"}
```

returns `host` (`bruh-dev`), a 0600 `config_file` and ready command lines:
`GIT_SSH_COMMAND="<git_ssh_command>" git push bruh-dev:/workspace/repo main`,
`rsync -a -e "<rsync_rsh>" dir/ bruh-dev:/workspace/dir/`, or `<ssh> 'tar -C /workspace -xf -' < x.tar`.
Use it rather than a mount to move a repository or many files: SSHFS pays a round trip per
file operation and is slower by orders of magnitude over IAP. The recipe (receiving repository,
shallow pushes) and measurements are in [`bruh-compute-gce`](../crates/compute-gce/README.md#bulk-transfer).
gce only; the VM must be running.

## Forward a development server port

Start Node/Bun/etc inside the sandbox with ordinary tools, then:

```json
{"action":"forward_port","computer":"dev","remote_port":3000,"local_port":3000}
{"action":"list"}
{"action":"unforward_port","computer":"dev","local_port":3000}
```

Open `http://127.0.0.1:3000` **on the controller**. Omit `local_port` (or use 0) to
allocate a free port; use the returned port when closing it. The listener is never
public: it binds controller loopback and connects to sandbox loopback. It supports
TCP/HTTP/WebSockets, not UDP, and does not publish ports on the Docker host.
Python (already in the sandbox image) implements the supervised data bridge.

Both mounts and forwards belong to the bruh session. They survive `detach`, but normal session exit closes listeners/active streams and unmounts
workspaces. Deletion refuses until access leases are closed. Each access broker
runs as one long GuestService call: when the call is cancelled or its
connection is lost (HTTP/2 keepalive declares a silent peer dead), the guest
daemon kills it, even if the controller disappears. Busy mounts produce cleanup warnings and are disconnected,
not lazily detached under open files. After a hard kill or busy shutdown, close
local users and recover a stale mount with `fusermount3 -u /tmp/sbx1`.

Forwards cap connections at 32. Idle TCP connections expire after ten minutes
(idle mounts do not). Access brokers for both mounts and forwards have a 24-hour
lifetime. Long-lived protocols should send heartbeats; recreate
an expired mount or forward explicitly. Avoid concurrent edits to Git state from both ends
of a mount. Native sandbox builds still bypass SSHFS.

## Development and verification

The sandbox speaks `GuestService` ([RFC 0026](rfcs/0026-sandbox-api.md),
`proto/bruh/sandbox/v1/guest.proto`); its generated Rust lives in
`crates/sandbox-api` (`just sandbox-proto`, verified by `just sandbox-proto-check`). Generated Rust is checked in; Cargo
builds and tests do not invoke Buf or fetch code generators. `cargo test` uses
in-process guest daemons and an offline Docker CLI fixture, not a network or
Docker daemon.

The image declares `dev.bruh.compute.protocol="2"` (GuestService on
`/run/bruh/guest.sock`). Containers created from older images (protocol `1`,
the removed `bruh.compute.v1` framed protocol) refuse `connect` with an error
asking to recreate the sandbox from the new image.

The opt-in live exercise provisions, retries creation, runs concurrent commands,
round-trips files, writes/fsyncs 256 MiB, performs parallel SHA256 work, and deletes
its container/storage (including a repeated deletion):

```sh
just compute-smoke bruh-docker-host volume
just compute-smoke bruh-docker-host tmpfs
```

These measurements exercise the workload path; they are not a controlled estimate
of container overhead. The RPC connection multiplexes work rather than spawning
`docker exec` per command. The daemon uses two Tokio worker threads and drains
excess command output without retaining it beyond the tool output limit.

Optional live access/cleanup checks (each uses a disposable sandbox):

```sh
cargo run -p bruh-compute-docker --example mount_smoke -- bruh-docker-host
cargo run -p bruh-compute-docker --example ports_smoke -- bruh-docker-host
cargo run -p bruh-compute-docker --example snapshots_smoke -- bruh-docker-host
```
