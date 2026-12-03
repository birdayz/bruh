# bruh-compute-sandbox

bruh's compute provider for a `bruh-sandbox-hostd` host. It is one client of the
host's public ConnectRPC API ([RFC 0026](../../docs/rfcs/0026-sandbox-api.md),
contract in [`proto/bruh/sandbox/v1`](../../proto/bruh/sandbox/v1)); the host's
storage, runtime, durability and recovery design is in
[`crates/sandbox-hostd/README.md`](../sandbox-hostd/README.md).

## Runtime choice

Each sandbox has a frozen runtime independent of CPU/RAM limits:

- `gvisor` is the light, fast-starting default for everyday development and builds.
- `firecracker` is a microVM with a real Linux kernel for Kubernetes, kernel
  features, and heavier workloads that need VM semantics. It has more startup
  and memory overhead; choose CPU/RAM limits separately and use an appropriate
  workload image. It is not a request for unlimited resources.

The host advertises its actual runtime offers. `check` and reservation refuse an
unavailable runtime; an empty offer list is not treated as implicit gVisor support.
There is no fallback. `offered_runtimes` uses passive `GetHost(check=false)`, so
provider/list discovery never starts a readiness/provisioning probe. Unreachable
hosts are reported by the CLI as unknown offers with a diagnostic.

`Config.runtime` defaults to explicit `gvisor`, including old saved records. The
request maps to `SandboxSpec.runtime`; `prepare` validates the returned effective
`Sandbox.runtime` and freezes the selected value in the serialized record. A
retry cannot change it or retarget a reservation. `compute.create` may override a
provider template only for a new named computer; Docker/Substrate providers
reject this runtime option. `compute.providers` returns runtime offers, while
`compute.list` includes each saved computer's selected runtime plus provider
`runtime_offers`.

Snapshots report their source runtime. A gVisor filesystem snapshot may be cloned
into a new Firecracker sandbox as an explicit upgrade. Firecracker snapshots
cannot be downgraded to gVisor; that refusal is enforced by the host before
reservation. Cold starts preserve the selected runtime and never migrate it.
Lifecycle `suspension_kind` comes from the host's explicit `Sandbox.suspend_mode`,
not from guessing based on `state`; it can be `memory` or `filesystem` while a
checkpoint is selected, including recovery-required state. Snapshot inspection
reports its explicit `mode`. Warm Firecracker snapshot clones must retain the
source's effective CPU/RAM limits and requests, network and Docker settings.

## Resource requests and burst caps

`cpu_millis` (1000 = one CPU) and `memory_bytes` remain hard per-sandbox caps.
Optional `cpu_request_millis` and `memory_request_bytes` choose smaller admission
baselines: CPU requests determine relative scheduling share under contention,
while idle capacity permits burst up to the CPU cap. Memory is allocated on
demand up to its hard cap; a request is accounting and best-effort reclaim
protection, not eagerly allocated or guaranteed resident RAM.

Requests must be positive and no greater than their effective caps. Omitted
requests default to the caps, except warm-memory snapshot clones inherit the
source's effective requests. Warm clones must retain **all** source effective
resources, including requests; that is the host's conservative compatibility
policy, not a claim that admission baselines are part of VM memory layout.
Filesystem-only clones may choose new requests and caps.

Explicit baselines require advertised `resource_requests`, which means the host
operator has enabled a bounded resource pool. Reservation and create check that
capability through passive `GetHost(check=false)` and fail closed if unsupported.
The pool admits active baselines while allowing the sum of caps to exceed its
budget. Paused sandboxes keep their admission; suspended sandboxes release it
and must pass admission again on start. Shared capacity is not a guarantee that
all sandboxes can burst simultaneously; pool memory pressure can reclaim or kill
workloads without taking down the control plane. Runtime-specific containment
and cooperative memory reclamation are documented in the [host guide](../sandbox-hostd/README.md).

```ts
// The configured sandbox_host provider must advertise resource_requests.
return await compute.create({
  computer: 'burst', provider: 'local',
  cpu_millis: 4000, memory_bytes: 4294967296,
  cpu_request_millis: 500, memory_request_bytes: 536870912
});
```

Requests and caps are frozen at reservation. `Config.effective_resources` is
observed, validated host metadata retained for retry comparison and inventory;
it never supplies request intent and is not a provider-template option. Original
optional fields remain distinct from resolved defaults. Missing older-host
metadata stays unknown. Retries compare frozen effective values, not a provider's
new defaults. Inspect/delete remain available if a pool capability is retired.
`compute.providers` and `compute.list` expose passive `resource_requests` support
and `resource_pool` budgets, active baseline/cap sums and the host's memory floor.
Saved entries and inspection report effective resources independently of intent.
Docker/Substrate reject these sandbox-host-only baseline options.

## Configuration

Config key `sandbox_host`:

```yaml
computer_providers:
  local:
    sandbox_host:
      endpoint: unix:///run/bruh-sandbox/hostd.sock
      image: docker.io/library/debian:bookworm-slim
      runtime: gvisor             # default; or firecracker for a real-kernel microVM
      # optional: platform (linux/amd64 only), cpu_millis, memory_bytes,
      # cpu_request_millis, memory_request_bytes (need advertised resource_requests),
      # pids_limit (default 4096), host_id (expected host identity),
      # network: none | full, docker: true (+ docker_storage_bytes),
      # remote_command (ssh:// only)
```

### Registering Firecracker for agents

Register the provider in the **controller's** configuration: if the agent runs
on a laptop and the VM host is the workstation, adding a workstation-local
provider does not configure the laptop. Use a current bruh client with the
`compute.*` namespace and runtime selection; restart an older running client
after upgrading its binary.

Once hostd offers Firecracker and the standard development image has been built
on that host, an agent can register it through `script`:

```ts
return await compute.provider_add({
  provider: 'firecracker',
  sandbox_host: {
    endpoint: 'ssh://user@vm-host',
    remote_command: '/home/user/bin/bruh sandbox',
    image: 'docker-daemon:bruh-sandbox:dev',
    runtime: 'firecracker',
    cpu_millis: 2000,
    memory_bytes: 2147483648,
    network: 'full'
  }
});
```

Use your own SSH user/host and remote executable path. For an agent on the host
itself, use `endpoint: 'unix:///run/bruh-sandbox/hostd.sock'` and omit
`remote_command`. Registration checks the host and saves the template; it does
not create or take ownership of any existing sandbox. Names seen in the host's
CLI inventory are not proof of another user's ownership, nor permission to
modify them. Create a fresh named computer for the task:

```ts
return await compute.create({computer: 'project-dev', provider: 'firecracker'});
// In a subsequent call, run this agent's tools there:
// return await compute.attach({computer: 'project-dev'});
```

The standard development image grants `sandbox` passwordless sudo **inside the
VM**; the agent can install OS packages and snapshot the prepared base. There is
no sudo create flag. Custom or older images may lack sudo. Docker is optional:
use `docker: true` with an image/snapshot containing the engine to have guestd
start and supervise it, including on cold clones. The guest uses bruh's own
PID 1, not systemd; other daemons can be started explicitly. A filesystem
snapshot keeps the installation and disk-backed Docker data, not a running
daemon. See the [base workflow](../sandbox-hostd/README.md#agent-setup-and-reusable-bases).

With the provider registered, users can simply ask the agent to create a
Firecracker sandbox or clone one of its saved base snapshots. The agent uses
`compute.snapshot`, `compute.list_snapshots`, and then `compute.create` with
`snapshot` set to the returned immutable snapshot ID. Direct `bruh sandbox`
commands also work without a provider, but their sandboxes and snapshots are
not automatically enrolled in the compute provider's saved inventory.

### Endpoints and transport

`endpoint` may also be `ssh://[user@]host[:port]`: each connection runs
`ssh -o BatchMode=yes … <remote_command> dial-stdio` (default `bruh sandbox`)
with the user's SSH configuration and `known_hosts`. The saved `host_id` still
refuses a retargeted endpoint. The remote host needs `bruh` installed, including
its `sandbox` subcommand. Explicit custom `remote_command` strings in frozen
records remain unchanged; the temporary `bruh-sandbox` compatibility launcher
supports old values. Quote an executable path containing spaces within the
command prefix, e.g. `remote_command: "'/opt/bruh tools/bruh' sandbox"`.

For direct user operations, use `bruh sandbox` without an agent:

```sh
bruh sandbox --host 'ssh://user@vm-host' host
bruh sandbox --host 'ssh://user@vm-host' create --name large --image debian:13 --runtime firecracker --cpu 4000 --memory 8G
bruh sandbox --host 'ssh://user@vm-host' list
bruh sandbox --host 'ssh://user@vm-host' mount dev ~/mnt/dev --background
bruh sandbox umount ~/mnt/dev
```

`docker: true` runs a Docker engine inside the sandbox (RFC 0026, "Docker inside
a sandbox"); it requires `network: full`, and `provider_check` fails unless the
host advertises `capabilities.docker`. Like the network it is sent at reserve,
frozen, and checked against the reservation.

`network` is `none` (loopback only, the default, omitted from saved records)
or `full` (outbound IPv4 through the host; RFC 0026, "Networking"). It is sent
as `SandboxSpec.network` at reserve and is part of the frozen creation spec, so a
retry cannot change it, and `prepare` refuses a reservation whose network differs.
`provider_check`/`provider_add` fail for `full` unless `GetHost` lists it in
`network_modes`; the operator enables it in the host config.

Endpoints are a Unix socket (`/path` or `unix:///path`) or `ssh://`. A Unix
socket must be served by root: the client refuses any other peer. Over `ssh://`
the host is trusted through SSH (`BatchMode`, the user's `known_hosts`), and the
remote `bruh sandbox dial-stdio` applies the same root-peer check to the host's
socket. Either way a saved record's `host_id` refuses a host that is not the one
it was frozen against.

`prepare` marks the configuration it returns `reserved: true`; only such a
frozen record is created, and only it refuses a different snapshot origin. A
configured `host_id` alone is the expected host, not a reservation. (Records
frozen before the marker are recognised by `host_id` plus an image pinned by the
host: `…@sha256:…`, or `docker-daemon:sha256:<image ID>` for a local image.)

### Migration from RFC 0025

The `runsc` config key and its `reservation` field are not migrated; a config
naming them does not load. The controller journal
(`<config>.compute-operations.json`) keeps loading: entries it can no longer read,
such as `runsc` creations and lifecycle intents, are ignored, so they never
block other providers, and are written back unchanged until a readable entry for
the same key replaces them. Their old sandboxes stay on the RFC 0025 host; remove
the entries by hand once those are gone. The phase operation IDs RFC 0025
journaled for creations are read and dropped: a creation is keyed by its sandbox
ID, and `operation` with that ID reports the sandbox (retry `create` to recover
it) rather than a host operation.

## Mapping

| bruh | host API |
|---|---|
| prepare(request_id, name) | `ReserveSandbox{sandbox_id = request_id, name = <computer>, labels {bruh.provider: <provider>}, spec}` |
| create / create_from_snapshot | `CreateSandbox{sandbox_id}` — empty spec: "as reserved" |
| delete | `DeleteSandbox` (`not_found` is success) |
| list / inspect / inspect_lifecycle | `ListSandboxes{labels}` / `GetSandbox` |
| snapshot / list / delete / inspect_snapshot | `SnapshotService` |
| pause / start / suspend_filesystem | `Pause/Start/SuspendSandbox{request_id = operation_id, expected_revision}` |
| operation | `OperationService.GetOperation` |
| exec / read / write / create_dir_all | host `GuestService` proxy with `bruh-sandbox-id: <id>`: `Run`, `ReadFile`, `WriteFile`, `MakeDirectory{parents}` |

- **Names.** Preparation requires the user-provided computer name and sends it
  as the host sandbox's name, not the provider label. Names are unique among all
  live sandboxes on that host, including reservations, across providers and
  controllers. A collision is refused, never adopted. Names must match
  `[a-z][a-z0-9-]{0,62}` and cannot be UUID-shaped. The host's reply must retain
  the requested name. Saved legacy unnamed sandboxes remain usable by UUID;
  creation does not rename them.
- **Prepare before save.** The sandbox ID is the reservation's idempotency key.
  `prepare` returns the configuration bruh freezes into the computer record: the
  image pinned by digest (`ResolvedImage.reference`) and the host's `host_id`.
  `create` refuses an unprepared configuration and sends only the ID, so a retry
  cannot resize, retag or repoint the reservation.
- **No retargeting.** The API carries no host ID per call. Before every mutation
  (create, delete, lifecycle, snapshot create/delete) a saved `host_id` is checked
  against `GetHost`; observations whose `Sandbox.host_id` differs are refused.
- **Lifecycle outcomes are data.** Modern operation states are `accepted`,
  `converged`, `failed` and `superseded`, projected from the public API's explicit
  outcome. Transport success does not mean convergence. The exact operation ID,
  action and target must match. A failed mutation RPC remains an error, including
  when its reply is lost: lookup history does not expose the original CAS and
  cannot prove that this submitted intent was accepted. The uncertain error
  retains its operation ID; a caller may replay only the exact original request,
  including `expected_revision`, so the host validates the complete frozen
  intent. Explicit refusals preserve their original code and message.
  Operation lookup is historical, read-only inspection, never a substitute for
  validation of a newly submitted or replayed mutation.
  Legacy records without an outcome retain `pending`/`completed`/`failed` spelling.
  Results retain `operation_generation` separately from current lifecycle data.
  A timeout or unrecorded refusal remains an error, never proof of rollback.
  Create and delete have no accepted return type in the generic provider, so
  they poll the operation without resubmitting intent. Create then re-reads and
  verifies current Ready rather than trusting historical convergence.
- **Lifecycle JSON** (`inspect_lifecycle`, operation results): `execution`
  (`reserved`, `creating`, `running`, `paused`, `suspended`, `recovery_required`,
  `deleting`, `deleted`, `unknown`, `unsatisfied`), `desired_execution`, `ready`
  (`true`/`false`/`unknown`), `generation`, `observed_generation`, `status_version`,
  `conditions`, `observed_at`, `revision`, `incarnation`, `suspension_kind`
  (`filesystem` or `memory`, from the host's explicit checkpoint mode), `checkpoint`, `residency`, `operation`, `error`.
  `effective_resources` reports host-resolved caps and baselines; missing legacy
  metadata remains unknown. The compute surface exposes filesystem suspension;
  the standalone CLI also exposes advertised Firecracker memory suspension.
  `generation` changes only with the desired execution or suspension mode;
  `revision` is an independent CAS epoch advanced by each accepted command,
  including no-op verification. Status refresh advances neither. A matching
  observed generation alone is not readiness. `Instance.state` is `not_ready`
  when the observed phase is Running without a current True Ready condition.
- **Ready admission and rolling upgrades.** Connect, port forwarding and mounts
  require a True Ready condition for the current generation and incarnation,
  verified against observed Running and desired Running. They never submit Start,
  change desired intent or provision implicitly. Missing structured status from
  an old host is Unknown, not Ready: upgrade hostd and these clients together
  before expecting new compute clients to create/connect. Legacy state remains
  visible for diagnosis, but is not sufficient evidence to enable execution.
  Paused/Suspended may be converged while not Ready; Paused with absent runtime
  is unsatisfied rather than a newly booted VM pretending to retain lost RAM.
  See the [controller contract](../../docs/specs/sandbox-controller.md).
- **Exec.** `Run{shell, working_directory, timeout_ms, output_limit_bytes:
  60000}`; stdout and stderr are merged in arrival order and capped at 60 000
  bytes. A guest-reported timeout is the error `command timed out`. Dropping the
  future resets the HTTP/2 stream, and the guest kills the process group.
- **One connection.** A provider opens one HTTP/2 connection lazily (so building
  a provider needs no runtime) and multiplexes every host call and guest call
  through it, reconnecting after a host restart.

Port forwards and mounts (bruh's compute tool, `crates/cli/src/computers/access.rs`)
go through the same `GuestService` proxy: `forward_port` listens on the
controller's loopback and opens one `GuestService.Connect` with an empty host
and `remote_port` per accepted connection. The guest tries `127.0.0.1` first,
then `::1` on failure, so IPv6-only loopback listeners work too;
`mount` runs `sshfs -o passive`
(with the hardened options of `bruh_sandbox_api::mount`, read-only by default) bridged to
an `Exec` of the image's `sftp-server`. Both hold the access lease that `delete`
takes exclusively. Snapshots are live (`snapshot_connected`): an active computer
and its mounts and forwards stay open during capture.

Capabilities: snapshots (live), pause, start, filesystem suspension, operation lookup,
lifecycle and snapshot inspection. Memory suspension, archive, evict and hydrate
are not offered.

## Tests

`tests/fake_host.rs` runs the provider against `testing::Fake` (feature `testing`, also used by the compute tool tests), an in-memory host serving the
generated services over a pipe. `tests/live.rs` needs a real root host and is
ignored: `BRUH_SANDBOX_LIVE_HOST=/run/bruh-sandbox/hostd.sock cargo test -p
bruh-compute-sandbox --test live -- --ignored`.
