# Substrate compute (experimental)

Direct network integration with [Agent Substrate](https://github.com/agent-substrate/substrate).
The controller uses the `ateapi.Control` gRPC API for actor lifecycle and a
WebSocket through the actor router carrying the sandbox's `GuestService`
([RFC 0026](../../docs/rfcs/0026-sandbox-api.md)) over HTTP/2.
No Docker context, SSH, `kubectl`, cloud CLI, or controller/model credentials
are installed in actors by this provider.

**Compatibility target:** upstream commit
`f69f41d36fccd9ac5535b320696381ac83b9089e`. The small read/create/delete protobuf
projections in `src/wire.rs`, `src/resources.rs`, and `src/egress.rs` use that
commit's field numbers. It deliberately
has no Update RPC: replacement updates with a partial message would lose fields.
Upstream is changing quickly; do not assume compatibility with arbitrary releases.
Offline tests cover schema-derived protobuf fixtures, lifecycle sequencing,
in-memory HTTP/WebSocket execution and wire/config invariants, not a live
Substrate installation. The live smoke example below is the acceptance gate for
your deployment, including its router's WebSocket handling. DinD is **not yet
validated** on this backend.

## Workstation + laptop over Tailscale

Run the Substrate infrastructure on the workstation; run bruh on either machine.
Both controllers reach the same private API and actor gateway over the tailnet.
Snapshots stay in the workstation's object store, not on the laptop. Neither
controller needs direct Kubernetes, worker, database, or object-store access.

This is **not** a single-daemon replacement for Docker. Provision and secure the
pinned upstream deployment first: Kubernetes, PostgreSQL, a suitable WorkerPool,
SandboxConfig (micro-VM additionally needs KVM and the upstream host setup), actor
router/tunnels, and snapshot object storage. A workstation-local S3-compatible
store is an option; credentials and endpoint configuration belong to upstream's
operator setup. bruh does not install upstream scripts or mutate your cluster.

Expose only the control API and actor gateway to authorized controller devices
using Tailscale ACLs/grants and host firewall rules. Keep workers, Kubernetes,
PostgreSQL and the object store private. Use authenticated control-plane policy,
not merely a routable API port. Use a dedicated Atespace for bruh. Operators must
verify policy behavior against their installed upstream version; old upstream
documentation and newer AccessPolicy RPCs may not describe the same release.

Prefer TLS with normal hostname verification (tailnet certificates or a private
CA). The API endpoint must support gRPC HTTP/2; the actor gateway must forward
HTTP/1.1 WebSocket upgrades and `Authorization` to the actor, preserve
`ate-target-actor`, and allow persistent sessions. It must not redirect the
connection or replace the execution credential with a control-plane credential.
Upstream's API guide specifies the routing header on WebSocket upgrade requests.
This integration uses the default actor port **80**, not the gateway's external
port. Configure the actor service accordingly.

Plain HTTP requires explicit `allow_http: true`. Only use it over an independently
trusted/encrypted path, e.g. a restricted tailnet, or loopback during development.
This switch never disables certificate verification on HTTPS. Do not expose
these endpoints on the public Internet or enable Tailscale Funnel for them.

## Configuration

Provision an Atespace and immutable ActorTemplate before registering a provider.
On each controller, create separate owner-only credential files:

* `api_token_file`: JWT accepted by the control API, scoped to the required
  operations/resources. It is read afresh for each RPC, supporting external rotation.
* `sandbox_token_file`: a separate random execution credential, 32–8192 printable
  ASCII characters. Deliver the matching value to the actor template through
  `BRUH_SANDBOX_TOKEN`, or an operator-provisioned file named by
  `BRUH_SANDBOX_TOKEN_FILE`. Never put the API bearer into an actor.

  `serve-http` reads these variables at startup, removes `BRUH_SANDBOX_TOKEN`,
  `BRUH_SANDBOX_TOKEN_FILE` and `BRUH_SANDBOX_ACTOR_UID_FILE` from its environment
  before running workload processes, and sets `PR_SET_DUMPABLE = 0` so
  unprivileged same-UID workloads cannot inspect `/proc/<pid>/environ` or process
  memory even if the runtime suppresses file capabilities. Anyone holding the
  execution credential can open sessions to sibling actors of the same template
  via the gateway (`ate-target-actor`) and read or release `/bruh/v1/checkpoint`
  on loopback. However, removing env vars does not scrub the kernel's initial
  `/proc/<pid>/environ` strings, and `bruh-sandbox:dev` (which `bruh-substrate:dev`
  inherits) grants UID 1000 passwordless `sudo` (`NOPASSWD: ALL`), which is
  effective inside Substrate actors where setuid is permitted. In that default
  dev image, the credential is protected only from environment inheritance and
  unprivileged same-UID inspection, not from root inside the actor (which can
  read `guestd`'s memory, `/proc/<pid>/environ`, or any token file). If
  workloads must not be able to obtain the execution credential, also disallow
  root/setuid elevation inside the actor (for example, drop `sudo` /
  `/etc/sudoers.d/sandbox` from the actor image or run with `no-new-privileges`
  and a port-8080 proxy) and ensure any `BRUH_SANDBOX_TOKEN_FILE` is unreadable
  by the workload UID (read by a privileged wrapper or separate UID before
  dropping privileges, or unlinked and closed after reading).

No secret values belong in compute tool arguments, checked-in manifests, image
layers, or logs. Literal environment entries are the pinned template API's env
mechanism; it does not support Kubernetes `valueFrom`/`envFrom`. Generate any
credential-bearing template request privately with your operator tooling, protect
it like a secret, and restrict reads of templates and snapshots. Actors with the
same template share its execution credential; use different templates/credentials
for different trust groups. This is not tenant isolation by credential alone.

Example `~/.bruh/config.yaml` (paths are local to each controller):

```yaml
computer_providers:
  workstation-substrate:
    substrate:
      api_url: https://substrate-api.example-tailnet.ts.net
      gateway_url: https://substrate-actors.example-tailnet.ts.net
      atespace: bruh
      template: bruh-dev-v1
      api_token_file: /home/me/.config/bruh/substrate-api-token
      sandbox_token_file: /home/me/.config/bruh/substrate-execution-token
      # ca_file: /home/me/.config/bruh/private-ca.pem
      timeout_secs: 300
      # allow_http: true
      # connected_snapshots: true  # requires the projected actor UID setup below
      # web_egress: true  # explicitly allow HTTP:80 and TLS passthrough:443
```

Or use `compute provider_add` with `provider: workstation-substrate` and the
same object under `substrate`. Docker options cannot be mixed with it.
`provider_check` validates the template and credential files but creates no actor;
execution readiness is checked at connect. Files must have absolute paths.
Endpoints are origins only, without embedded credentials, path, query or fragment.

Normal tool flow:

```json
{"action":"create","computer":"dev","provider":"workstation-substrate"}
{"action":"attach","computer":"dev"}
```

Then the attached agent's `bash`, `read`, `write`, etc. run there. Creation records are
saved before provisioning and freeze the backend settings and snapshot origin.
Changing a provider does not redirect existing resources. Creation attaches
nothing. `attach` does not provision missing actors or explicitly
resume suspended actors: retry `create` to recover/resume first. Gateway routing
itself can auto-resume upstream. A lost session is replaced by a new one on the
next call; no call is ever replayed.

Use the same provider name, endpoints and Atespace on the two controllers for a
shared snapshot inventory. Each controller has its own saved computer names and
request IDs unless you intentionally share configuration. Do not independently
manage the same saved request from two controllers at once. Local lifecycle locks
do **not** serialize different config files or machines. Credentials are not copied
or synchronized by bruh.

## Create-time CPU and memory

```json
{"action":"create","computer":"small","provider":"workstation-substrate","cpu_millis":1000,"memory_bytes":1073741824}
```

`cpu_millis` is 1000 per CPU; `memory_bytes` is bytes (1 GiB = 1073741824).
Omitted limits keep the template's values. MicroVM overrides require whole vCPUs
and whole MiB of memory, at least 128 MiB; the workload may need more to boot.
CPU must be positive and below 1000 cores. Available worker capacity still bounds
placement: selecting a larger size does not increase worker-pool or host limits.
Worker memory must also cover microVM/runtime overhead, not just guest RAM.
There is no live resize; a retry with different limits fails before provisioning.

The pinned API puts limits on immutable ActorTemplates, not on individual Actors.
bruh prepares a content-addressed size template from the configured base, preserving
all untouched protobuf fields (including container credentials, security, storage,
identity projections and worker placement). The name includes the base template UID
and resulting content hash. Only top-level resource limits, metadata and server-owned
status are replaced; no partial Update RPC is used. Existing collisions must match
exactly. This requires Get/CreateActorTemplate permission in addition to actor access.
The resolved template and `sizing` selection are frozen in the saved creation record.

Size templates and their golden snapshots are reusable supporting resources. They
can remain after a failed create or actor deletion; bruh never deletes them implicitly.
Operators may retire unused `bruh-<provider hash>-size-*` templates only after checking
all actors, tags and saved records that depend on them. A base-template replacement
creates a different size-template generation, never mutates an old one.

Memory-snapshot clones must use the original size/template generation. For a snapshot
from a sized computer, pass the same overrides with the same base provider (or use a
provider pinned to the resolved template). A different size is refused; bruh does not
resize a captured VM or create a new template to bypass the snapshot UID check.

## Optional outbound web access

Substrate defaults to deny outbound traffic except DNS. `web_egress: true` explicitly
installs each actor's policy during create, including snapshot clones: HTTP to any
hostname on TCP 80 and TLS passthrough to any SNI hostname on TCP 443. TLS stays
end-to-end, with normal certificate verification; no MITM CA or injected credentials.
This is hostname/port policy, **not a public-IP-only filter**. Do not use it as a
promise that private destinations are unreachable. Raw SSH, arbitrary TCP ports,
UDP except DNS, and IPv6 are not enabled; upstream also limits HTTP upgrades.

Policies belong to actors, not templates or snapshots. After an uncertain create,
a retry reads/verifies the policy or creates it if absent. A conflicting operator
policy is never overwritten, and policy errors do not report successful creation.
Saved legacy configs default to false and remain externally managed. Updating a
provider enables future computers only; existing actors need an explicit operator
policy change. No inbound ports, Kubernetes/network filters, or controller credentials
are changed by this option.

## Actor image and template contract

Build `bruh-sandbox:dev` using `crates/sandbox-guestd/Dockerfile`, then the network image:

```sh
docker build -f crates/sandbox-guestd/Dockerfile -t bruh-sandbox:dev .
docker build -f crates/compute-substrate/image/Dockerfile -t bruh-substrate:dev .
```

Publish/pin the resulting image where your workers can pull it. The derivative
uses `tini`, runs as UID 1000, and gives only the sandbox service binary the
`NET_BIND_SERVICE` file capability so it can listen on port 80. The runtime must
allow that capability and file capabilities; if its security policy suppresses
them, supply a separately managed port-80 proxy to the non-root service on 8080.
Do not silently switch the workload to privileged/root mode.

The template needs:

* A container using that pinned image; writable `/workspace`, shell, and normal
  development utilities. Entrypoint: `tini -- bruh-sandbox-guestd serve-http 0.0.0.0:80`.
* Exactly one of the execution-token environment settings above. The service
  refuses missing, short or malformed credentials. `/healthz` is an unauthenticated
  liveness endpoint, not a permission check.
* A `wakeup_probe` for HTTP `/healthz` on port 80 so `ResumeActor` waits until the
  service listens. Without it, connect can fail immediately after resume; retry
  connection explicitly rather than replaying commands.
* A matching `sandbox_config`, worker selection and resource limits. For the
  workstation use micro-VM if your intended workload needs a real Linux kernel;
  upstream configuration, kernel features and memory sizing still matter.
* FULL `snapshot_config.on_commit` and compatible `on_pause`, plus private
  snapshot storage. Use durable-dir volumes where appropriate; **no external/CSI
  volumes** for bruh snapshots. Ordinary `/workspace` rootfs writes are included
  in FULL captures. Keep requested clone state off uncaptured external storage.

The network service can also be run directly for development:

```sh
BRUH_SANDBOX_TOKEN_FILE=/absolute/execution-token bruh-sandbox-guestd serve-http 127.0.0.1:8080
```

It accepts at most 16 authenticated sessions and limits WebSocket frames/messages
to 64 KiB. Each session (`GET /bruh/v1/session`, binary messages only) carries
one HTTP/2 connection to `GuestService`, the same service the guest serves on
its Unix socket; the controller multiplexes its calls on it and opens a new
session when one is lost. HTTP/2 keepalive pings (every 10 s, 20 s timeout)
detect a silent peer and keep gateways from idling the session out. Losing a
session cancels its calls and kills their process groups; this is **not**
durable detached execution, and a lost call is never replayed.

Actor images built before RFC 0026 serve the removed `bruh.compute.v1` framed
protocol on their sessions; connecting to them fails the GuestService check.
Rebuild the image, publish a new template and recreate such actors.

`Hold` and `Release` are not served over sessions (they answer
`unimplemented`). The drain fence stays the HTTP checkpoint routes below rather
than moving onto `GuestService`, because it must (a) bind to the actor UID
projection, so a restored clone drops a fence inherited from its source, which a
token-only `Hold` cannot express, and (b) fence whole sessions, not just calls:
a fenced actor refuses new sessions, which a call carried inside a session cannot
do. Both mechanisms share the guest's call gate: idle and checkpoint admission
also require that calls of already closed sessions have finished their cleanup
(process groups dead, blocking file work returned), and a held checkpoint also
closes that gate.

## Snapshots and failure recovery

```json
{"action":"detach"}
{"action":"snapshot","computer":"dev","snapshot":"base"}
{"action":"list_snapshots","provider":"workstation-substrate"}
{"action":"create","computer":"clone","provider":"workstation-substrate","snapshot":"<returned immutable ID>"}
```

With `connected_snapshots: true`, the computer stays logically connected. Each
complete command/file operation owns its own leased WebSocket, closed when the
operation completes; idle catalog entries and retained request handles hold no
execution socket. Snapshotting atomically acquires the guest's authenticated admission
fence across all controllers. Active operations return **busy** without cancellation;
new operations are rejected while the fence is held and are never silently replayed.
After suspend/tag/resume, the owner releases the fence. The same computer handle
works again immediately, without detach/attach.

This mode requires `BRUH_SANDBOX_ACTOR_UID_FILE` pointing
to a read-only Substrate `systemInfo.actorMetadata` projection of `uid`. The file
must be regenerated on every restore, not baked into the image or checkpoint.
The guest re-reads it for admission: a clone discards the source's fence, while the
source retains it until its owner releases it. New clients bind connections to the
expected actor UID. Example protojson-shaped template volume (mount at
`/run/ate-identity`, set the variable to `/run/ate-identity/uid`):

```yaml
volumes:
- name: identity
  systemInfo:
    dataSources:
    - actorMetadata:
        items:
        - field: ACTOR_METADATA_FIELD_UID
          path: uid
```

The flag defaults to false for compatibility with existing images and saved records.
In that legacy mode, detach and quiesce **all** clients first, including clients on the other
controller. The compute tool rejects a source any agent in its session is attached to, but
also asks the guest's authenticated `/bruh/v1/idle` endpoint to refuse capture
while any execution session remains. Old request handles or accepted work can
retain a session after detach; finish/cancel that work and retry in a later
model step. This preflight is not a distributed lock: no controller may connect
between it and suspension. Do not assume commands can survive checkpointing. Independently supervised services
inside a FULL snapshot are upstream process state, not bruh reconnectable jobs.

The connected-mode fence is a nonce-owned lock, not a timeout that might expire
mid-capture. A lost/cancelled lifecycle call can deliberately leave admission closed.
Its error identifies the checkpoint nonce. After inspecting the source through the
control plane and ensuring no capture is still in flight, resume it if needed and
release the fence with authenticated `DELETE /bruh/v1/checkpoint/<nonce>`, routing
to that source with `ate-target-actor` and supplying `bruh-actor-uid`. Authenticated
`GET /bruh/v1/checkpoint` returns the held nonce (204 when none). Never clear a
fence just because a timeout elapsed; another controller may still own the capture.
Clones clear only a fence belonging to a different projected actor UID.

After the quiescence preflight or admission fence, capture is `SuspendActor` → `CreateTag` →
`ResumeActor`. FULL snapshots include
memory, root filesystem and durable directories according to the selected upstream
runtime. A previously suspended source stays suspended. DATA-only templates and
external volumes are refused before suspension. Tags own their snapshot copies;
clones receive independent writable state. Memory and files can contain secrets,
including the execution credential. Secure snapshot storage and its backups.

This does **not** promise instant snapshots: at the pin, micro-VM rootfs writable
uppers and durable directories are tarred during checkpointing. Large disk deltas
can still dominate source downtime. Measure your workload. DinD needs separate
validation of guest capabilities, cgroups, storage driver and restoration of
`/var/lib/docker`; bruh does not assert those work merely because FULL exists.

Snapshot IDs contain the Atespace, provider-owned tag name and immutable tag UID.
A same-name retry returns the original complete tag, never captures new state.
A reused tag name with a different UID cannot satisfy a saved origin. Cloning
checks the template UID; do not repoint a saved provider to a replacement template.

If a timeout, cancellation, process exit or network failure interrupts capture:

1. Inspect the source and list snapshots; do not assume failure means no capture.
2. A failed tag RPC still attempts to resume a formerly running source. Cancellation
   or an uncertain suspend/resume response can leave it suspended. Retry `create`
   for that saved source to resume explicitly after inspecting its state.
3. A complete tag can be reused even if source recovery is still pending. Retrying
   the same capture does not implicitly resume a source left suspended earlier.
4. An incomplete tag is refused, not overwritten or deleted automatically. Inspect
   it with upstream operator tools and explicitly recover/delete it before retrying.
   bruh's safe deletion path requires a complete, identity-checked snapshot.
5. Transitioning/crashed actors are never destructively recreated as recovery.
   Use upstream diagnostics/recovery or explicit `compute delete`.

Actor/tag names use a hash of the provider name and the saved request/snapshot
name. Names are ownership markers, **not access-control boundaries**; reserve this
namespace for bruh. Delete RPCs include both the just-read resource UID and version.
Saved clone origins block snapshot deletion, even if provisioning never completed.
Deletion also checks **all visible actors in the Atespace**, including other
providers' actors, for `source_tag` references. The pinned upstream does not enforce
this dependency itself. Give inventory permission over the whole Atespace and
serialize lifecycle mutations across controllers/operators: external mutations
between the dependency check and delete remain a race. Never delete borrowed tags
through unrelated operator tooling.

`mount`, `forward_port` and filesystem overrides are currently unsupported by this
backend and fail explicitly. Snapshot/provider removal is scoped; no global prune.

## Verification

Offline checks (no network in Cargo tests):

```sh
CARGO_BUILD_JOBS=2 cargo test -p bruh-compute-substrate -p bruh-computers -p bruh-sandbox-guestd -- --test-threads=1
```

Opt-in **live**, using an already configured deployment and a private JSON file
containing the `substrate` object itself (not the surrounding provider entry):

```sh
CARGO_BUILD_JOBS=2 cargo run -p bruh-compute-substrate --example substrate_smoke -- /absolute/config.json
```

It creates disposable actors/tags, verifies command/file transport and independent
snapshot clones, then attempts explicit cleanup. It does not deploy Substrate,
modify existing actors or exercise DinD. Keep its printed recovery IDs if cleanup
fails. Successful local transport tests alone do not establish live upstream,
Tailscale, snapshot-performance or DinD compatibility.
