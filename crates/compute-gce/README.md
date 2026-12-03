# Google Compute Engine compute (experimental)

One Compute Engine VM per sandbox. The controller talks to the Compute Engine
REST API (`compute.googleapis.com/compute/v1`) for lifecycle and snapshots, and
reaches the sandbox's `GuestService` ([RFC 0026](../../docs/rfcs/0026-sandbox-api.md))
over HTTP/2 through an OpenSSH subprocess that runs
`bruh-sandbox-guestd connect /run/bruh/guest.sock` in the VM. SSH host keys are
pinned from the instance's guest attributes, never trusted on first use.
No control-plane credential is installed in a VM: instances have no service
account unless you configure one.

Offline tests run against an in-memory fake of the API. The live smoke example
below is the acceptance gate for a real project.

## Configuration

Example `~/.bruh/config.yaml`:

```yaml
computer_providers:
  gcp-dev:
    gce:
      project: my-project
      zone: europe-west1-b
      machine_type: e2-standard-4      # e2: cheapest family
      image: projects/my-project/global/images/family/bruh-sandbox
      disk_type: pd-balanced           # clones of an instant snapshot inherit the source's type
      # disk_bytes: 107374182400     # whole GiB, at least the image size
      network: bruh-sandboxes          # created when absent; existing networks are used as-is
      # subnetwork: dev                # an existing subnetwork in the zone's region; never created
      # subnet_range: 10.210.0.0/24    # of the subnetwork <network> created when subnetwork is omitted
      external_ip: true
      # iap: true                    # tunnel SSH through IAP instead of a public IP
      ssh_source_ranges: [203.0.113.7/32]   # of the rule <network>-ssh; default with iap: 35.235.240.0/20
      spot: true
      spot_termination_action: stop  # stop (keep disk) | delete
      max_run_duration_secs: 28800
      # nested_virtualization: true
      # service_account: sandbox@my-project.iam.gserviceaccount.com
      # network_tags: [bruh-sandbox]
      ssh_user: bruh
      ssh_private_key_file: /home/me/.config/bruh/gce-ssh      # <path>.pub is installed
      snapshot_promotion: on_delete    # default: zonal instant snapshots only (see Snapshots)
      # credentials: {type: service_account_file, path: /home/me/.config/bruh/gce-sa.json}
      # snapshot_storage_location: europe-west1   # standard copies only; default: the zone's region
      timeout_secs: 600
```

`ssh_private_key_file` must be an absolute controller path to an unencrypted
key whose `.pub` sits beside it: `ssh-keygen -t ed25519 -N '' -f ~/.config/bruh/gce-ssh`.
`cpu_millis`, `memory_bytes` and `snapshot` are provider-resolved create-time
fields frozen in creation records; do not set them by hand. `provider_check`
validates credentials, project, zone, image and key but creates nothing.

Create-time overrides: `cpu_millis` must be whole vCPUs and `memory_bytes` a multiple
of 256 MiB; they select the custom machine type `<family>-custom-<vcpus>-<mib>`
of `machine_type`'s family (`e2`, `n1`, `n2`, `n2d`, `n4`). `disk_bytes` is whole GiB
and may grow a restored disk, never shrink it.

## Credentials

The recommended setup is one zone, no high availability, nothing regional unless forced: Spot `e2`
VMs, `pd-balanced`, `snapshot_promotion: on_delete`. It is the cheapest and fastest configuration
this provider has.

The controller needs `compute.instances.*`, `compute.disks.*`, `compute.images.useReadOnly`,
`compute.snapshots.*` and `compute.instantSnapshots.*` on the project (e.g.
`roles/compute.instanceAdmin.v1`), `compute.networks.get`, `compute.subnetworks.get`/`use` and
`compute.firewalls.get`, plus `compute.networks.create`, `compute.subnetworks.create` and
`compute.firewalls.create` while any part of the network is still missing (e.g. `roles/compute.networkAdmin`
and `roles/compute.securityAdmin` once, or create the network yourself), plus `roles/iam.serviceAccountUser` only when a
`service_account` is configured.

* `credentials: application_default` (default): Google's Application Default Credentials, in order
  `GOOGLE_APPLICATION_CREDENTIALS`, `~/.config/gcloud/application_default_credentials.json`
  (`gcloud auth application-default login`), then the metadata server. Both `service_account` and
  `authorized_user` key files work.
* `gcloud`: `gcloud auth print-access-token`, cached briefly (60 s) and invalidated on HTTP 401.
  gcloud's own login can go stale independently of ADC; a persistent
  `401 invalid authentication credentials` means `gcloud auth login`.
* `service_account_file`: an explicit JSON key; the provider signs an RS256 JWT bearer grant itself.
* `metadata`: the metadata server only, when the controller itself runs on GCE.

Tokens are never logged and never sent to a VM.

## Networking and SSH

All sandboxes of a provider share one VPC network, `network` (default `bruh-sandboxes`). Before
the first VM is created the provider ensures it like a PUT: each part is read by name, used as it is
when it exists (operator-made ones included; nothing is ever modified), and created only when absent,
waiting for each before the next:

1. the network, custom mode (`autoCreateSubnetworks: false`);
2. unless `subnetwork` is set, the subnetwork `<network>` in the zone's region with `subnet_range`
   (default `10.210.0.0/24`). A configured `subnetwork` must already exist and is never created;
3. the firewall rule `<network>-ssh`: INGRESS allow `tcp:22` from `ssh_source_ranges`, or with `iap`
   and no ranges from IAP's `35.235.240.0/20`. Without `iap` there is no safe default: create fails
   unless `ssh_source_ranges` is set or a rule of that name exists. An existing rule is left alone,
   whatever it allows.

The creates use deterministic `requestId`s, and an `alreadyExists` from a concurrent creator is
treated as success. `delete` never touches the network, subnetwork or firewall rule; remove them
yourself once no provider uses them. `provider_check` reports which parts exist and which a create
would make, creating nothing. A dedicated network keeps other rules (e.g. a blanket `0.0.0.0/0` SSH
rule on `default`) off the sandboxes; pointing `network` at `default` works too.

* **External IP** (default): the VM gets an ephemeral public IPv4 and the controller
  connects to it. Set `ssh_source_ranges` to the controller's egress IP.
* **IAP** (`iap: true`, recommended): SSH goes through
  `gcloud compute start-iap-tunnel NAME 22 --listen-on-stdin`. Unless `credentials: gcloud`,
  that gcloud authenticates with the provider's own access token
  (`CLOUDSDK_AUTH_ACCESS_TOKEN`, refreshed while a connection lives), so gcloud's login state
  does not matter. Needs the IAP API and `roles/iap.tunnelResourceAccessor`; the created rule then
  allows `tcp:22` from `35.235.240.0/20` only. IAP authorizes by IAM identity, so no controller
  IP is allowlisted. Keep `external_ip: true` for outbound traffic without Cloud NAT; with no
  other ingress rule, the public IP accepts nothing.

The VM's `bruh` login comes from instance metadata: `ssh-keys=<ssh_user>:<public key>`,
with `enable-oslogin=FALSE` and `enable-guest-attributes=TRUE`. `google-guest-agent`
installs the key, publishes the VM's freshly generated host keys under guest attributes
`hostkeys/`, and `connect` reads them through the authenticated API into a per-instance
`known_hosts` (`StrictHostKeyChecking=yes`, `HostKeyAlias=<instance>`). A VM whose
guest attributes are missing is not connectable; there is no TOFU fallback.

`google-guest-agent` adds `ssh_user` to `google-sudoers`, so the SSH login has
passwordless root, as the image's `bruh` user already does by sudoers. Treat the
VM, not the user, as the isolation boundary.

## Mounts and port forwards

`compute.mount` and `compute.forward_port` use the VM's own sshd with exactly the options of
`connect` (key, `IdentitiesOnly`, `BatchMode`, `StrictHostKeyChecking=yes` against the pinned
per-instance `known_hosts` and `HostKeyAlias`, `ServerAliveInterval`, the IAP `ProxyCommand`
with its `CLOUDSDK_AUTH_ACCESS_TOKEN`), built in one place so the three cannot drift.

* **Mount**: controller `sshfs -o passive` with the hardened options every provider shares
  (contained symlinks, `nodev,nosuid,noexec`, no caching, files owned by the controller user;
  `ro` unless `read_only: false`), its stdio bridged to an `ssh` session running the image's
  `/usr/lib/openssh/sftp-server -d /workspace` (`-R` when read-only; other usual paths and
  `PATH` are tried after it). The VM must be RUNNING; nothing is started.
* **Forward**: one `ssh -N -T -o ExitOnForwardFailure=yes -L 127.0.0.1:L:localhost:R` child per
  forward (the VM's sshd tries every address of `localhost`, so a service bound to `::1` only, such as
  Vite under recent Node, is reached as well as one on `127.0.0.1`); `local_port: 0` picks a free
  controller port first. The call returns once `ssh` is listening, and fails with `ssh`'s stderr if
  it exits first.

Both are owned by the session: `unmount`/`unforward_port` or session exit kill the `ssh`/`sshfs`
process groups. They hold the shared access leases of every provider, so `delete` is refused
while one is open. Snapshots are captured live and need not close them. Measured over IAP on
spot `e2-small`: mount 0.4 s, forward 1.6 s after `connect`.

Live check: `cargo run -p bruh-compute-gce --example gce_access -- CONFIG.json` (one provider's
`gce` config as JSON) creates a VM, mounts read-write, writes locally and reads back in the VM,
forwards a port to `python3 -m http.server`, fetches through it, and deletes the VM.

## Bulk transfer

SSHFS pays an SFTP round trip per operation, and over IAP that is about 43 ms with stalls of
seconds. Anything made of many small operations (`git clone`/`fetch` into the mount,
`cp -r`, `ls -lR`) crawls. For bulk data use a native SSH route: one stream instead of thousands
of round trips.

`compute.ssh_config({computer})` (gce only; the VM must be RUNNING, nothing is started) pins the
host keys exactly like `connect`, then writes `<state dir>/<provider hash>/ssh_config/<instance>`
(mode 0600) with one `Host bruh-<computer>`. It carries `HostName` (the external IP, or the
instance name with IAP), `User`, `IdentityFile` and the options `connect` uses (same builder). It returns
`{host, config_file, ssh, git_ssh_command, rsync_rsh}`, the last three being `ssh -F <file> [<host>]`.
`delete` removes the file. The file holds no secret. With IAP its `ProxyCommand` is
`bruh compute iap-proxy --config <config.yaml> --provider <name> --instance <i> --zone <z> --project <p>`:
it reads the provider from that config, gets the provider's own access token, and execs
`gcloud compute start-iap-tunnel <i> 22 --listen-on-stdin` with `CLOUDSDK_AUTH_ACCESS_TOKEN`.
Each SSH connection gets a fresh token that way. With `credentials: gcloud` the `ProxyCommand`
is that gcloud command itself. A stop/start can change the external IP; call `ssh_config` again.

Git, with `F` the returned `config_file` and `H` the `host`:

```sh
ssh -F $F $H 'git init -q -b main /workspace/repo &&
  git -C /workspace/repo config receive.denyCurrentBranch updateInstead &&
  git -C /workspace/repo config receive.shallowUpdate true'
GIT_SSH_COMMAND="ssh -F $F" git push $H:/workspace/repo main   # checks main out in /workspace/repo
```

For a big history, push a shallow clone: `git clone --depth=1 --branch main file://$PWD /tmp/x`
(`file://` is required for `--depth`), then push from `/tmp/x`. Files: `rsync -a -e "ssh -F $F" dir/ $H:/workspace/dir/`
or `tar -C dir -cf - . | ssh -F $F $H 'mkdir -p /workspace/dir && tar -C /workspace/dir -xf -'`.

Measured 2026-11-20 over IAP, spot `e2-small` in `europe-west1-b`, from a residential controller:

| transfer | time |
| --- | --- |
| `ssh_config` on a connected VM | 0.4–0.7 s |
| `ssh -F … true` (IAP tunnel setup included) | 1.5–1.7 s |
| `cat 256MiB \| ssh` upload, random bytes | 48–84 s (3–5.6 MB/s) |
| 256 MiB download over `ssh` | 24 s (11 MB/s) |
| local `git clone --depth=1` of a 4.2 GB repository (235 MB pack, 32,762 files) | 14 s |
| `git push` of that shallow clone, checked out with `updateInstead` | 82–101 s |
| the same at `--depth=8` (263 MB) | 64 s |
| `rsync -a` / `tar \| ssh` of 999 files, 21 MB | 6.3 s / 5.6 s |
| SSHFS `cp -r` of 30 files, 219 KB | 55–74 s |
| SSHFS `cp -r` of 200 files, 1.6 MB | over 300 s (125 done) |
| SSHFS `ls -lR` of 50 entries | 187 s |
| SSHFS `git clone --depth=1` of a 30-file repository | over 200 s |

IAP throughput varied by about 2× between runs, so the tunnel is the limit, not git or rsync. A
full-history push of the same repository (4.2 GB) would take 15–25 min at these rates; push a
shallow clone. SSHFS options did not help: `max_conns=4`, `kernel_cache`,
`Ciphers=aes128-gcm@openssh.com` and a NumPy-enabled gcloud stayed within the run-to-run noise
(`cp` of 30 files 57–67 s against 56–74 s for the defaults). `max_conns` cannot work with the
single passive stream anyway, and `kernel_cache` or any entry/attribute caching would serve stale
data after the VM writes. The mount options are unchanged.

Live check: `cargo run -p bruh-compute-gce --example gce_transfer -- CONFIG.json PROVIDER PROXY...`
creates a VM, writes its `ssh_config` with `ProxyCommand PROXY...`, mounts it at `$MOUNT` when set, prints
the access as JSON, and deletes the VM once `$STOP` exists. `PROVIDER` must name the same
config in the config file that `PROXY` reads, e.g. `bruh compute iap-proxy --config C --provider PROVIDER`.

## Spot VMs

`spot: true` creates `provisioningModel=SPOT`, `automaticRestart=false`,
`onHostMaintenance=TERMINATE` and the chosen `instanceTerminationAction`:

* `stop` (default): preemption or `max_run_duration_secs` leaves a TERMINATED VM whose disk
  survives. `connect` fails (it never starts anything); use the lifecycle `start` operation
  to boot it again. Memory is gone; the disk is crash-consistent.
* `delete`: the VM and its boot disk disappear; the computer is lost. Keep snapshots.

Preemption is not an error in the provider: it is a state (`terminated`) reported by
`inspect` and `inspect_lifecycle`. GCE spot capacity can also be unavailable at create time;
that failure is returned as is.

## Runtime cap

`max_run_duration_secs` (provider default, or per computer:
`compute.create({..., max_run_duration_secs: 3600})`, frozen at create) sets GCE's
`scheduling.maxRunDuration` on Spot and on-demand VMs alike. GCE itself stops the VM
once it has run that long, so a forgotten sandbox stops costing compute even when no
controller is running. The disk survives (unless `spot_termination_action: delete`);
lifecycle `start` boots it again with a fresh cap. Range: 30 s to 120 days.

## Image contract and build

The image is Debian 13 (trixie) with:

* user `bruh` uid/gid 1000, home `/home/bruh`, `/workspace` owned by it, `TMPDIR=/var/tmp`,
  passwordless sudo, the development tools from `crates/sandbox-guestd/Dockerfile`
  (git, curl, jq, ripgrep, fd, build-essential, python3/pip/venv, rsync, ...), optional docker-ce
  with `bruh` in the `docker` group;
* `/usr/local/bin/bruh-sandbox-guestd`, built against trixie's glibc by the same Docker build
  stage as the container image, run by `bruh-sandbox-guestd.service`:
  `bruh-sandbox-guestd serve /run/bruh/guest.sock` as `bruh`, `RuntimeDirectory=bruh` (mode
  0700), `Restart=always`; the controller bridges to it with `bruh-sandbox-guestd connect`;
* `google-guest-agent` (from the stock Debian GCE image) for SSH keys and host-key publication;
* no SSH host keys (each VM generates its own at first boot), an empty `machine-id`, no
  `authorized_keys`, and unneeded units disabled (exim4, apt timers, nvmf-autoconnect,
  OS Login cache, osconfig agent) to cut boot time.

Build it in your project (needs `gcloud` with Compute access, `docker`, and `ssh`):

```sh
PROJECT=my-project ZONE=europe-west1-b crates/compute-gce/image/build-image.sh [--docker] [--profile dev-tools] [--binary PATH]
```

`NETWORK`/`SUBNET` select the builder's network (it needs an external IP and SSH from
you), `IMAGE_FAMILY` defaults to `bruh-sandbox`, `IMAGE_NAME` to `bruh-sandbox-<timestamp>`.
The script builds the guest binary in Docker, boots a throwaway spot `e2-small` builder from
`debian-cloud/debian-13` with a throwaway key and no project SSH keys, runs
`image/setup-guest.sh`, stops the builder, creates the image in the family, and deletes the
builder on every exit path.

`--profile dev-tools` (requires `--docker`, use `DISK_GB=30` or more and a separate `IMAGE_FAMILY`, e.g.
`bruh-sandbox-dev-tools`) additionally runs `image/setup-dev-tools.sh` after `setup-guest.sh`: Go (`/usr/local/go`),
Node LTS (`/usr/local/lib/nodejs`), bazelisk (also as `bazel`), bun (and `bunx`), tilt, k3d, kubectl and
helm, all linked or installed in `/usr/local/bin` so a non-login `bash -c` finds them, plus persistent
`fs.inotify.max_user_instances=1024` and `max_user_watches=1048576`. Versions are pinned at the top of
the script and every download is checked against the checksum the upstream release publishes. Bumping
a version means rebuilding the image; with spot and `max_run_duration` this is cheaper than
installing the tools in every new VM.

The script prints the image `selfLink`; point `image:` at the family
(`projects/P/global/images/family/bruh-sandbox`) or the exact image. A new family member does
not affect existing computers: their boot disks are already created.

## Snapshots

`snapshot` takes a crash-consistent, in-place capture while the VM keeps running
(`snapshot_connected`): a best-effort `sync` through the guest, then a zonal **instant
snapshot**, which is READY in seconds regardless of disk size. The call returns at that point.

`snapshot_promotion` decides when a durable standard snapshot (a copy in the zone's region, or
`snapshot_storage_location`) exists:

* `on_delete` (default): the snapshot is the instant snapshot **only**. It is zonal, the cheapest
  and fastest option, and lives in the VM's zone. The standard copy is made only when the source
  disk is about to be deleted; `delete` then waits for it (up to `max(timeout_secs, 1800 s)`)
  and, on timeout, **refuses and leaves the VM in place** so nothing is lost.
* `eager`: the standard copy is started right after capture (not waited for), so the snapshot is
  durable and clonable from other zones as soon as it completes, at the price of regional storage
  and the first full copy.

Common rules:

* Resource names are `bruh-<provider hash>-s-<sha256(name)[..32]>` for both kinds; the description
  holds `{name, source_request_id}`. The same name and source returns the existing snapshot; the
  same name from another source is an error. Names are 1–63 of `[a-z0-9.-]`.
* The snapshot ID is immutable: `gce:<project>:<resource name>:<numeric id>`.
* `create_from_snapshot` (and `snapshot:` in config) creates a disk first, from the instant
  snapshot if it exists in the VM's zone and is READY, otherwise from the standard snapshot
  (waiting for it), and attaches it as the boot disk with auto-delete. A clone from an instant
  snapshot **inherits the source disk's type** (GCE requires it); `disk_type` is ignored there and
  only applies to standard-snapshot restores.
* `inspect_snapshot` reports residency: `local` (instant only), `local_remote`, or `remote`
  (standard only, after the source disk is gone), with each part's status.
* An instant snapshot dies with its source disk, which is why `delete` promotes first. Named
  snapshots therefore survive source deletion, but a source that cannot be promoted cannot be deleted.
* There is no memory snapshot. Restores boot a new VM with a fresh host key.

### Speed

Measured on 2026-11-20 against `europe-west1-b`, spot `e2-small`, 10 GiB `pd-balanced` boot disk
with about 800 MB in use, `snapshot_promotion: on_delete`. First block: this provider end to end
(`gce_smoke`); second block: raw REST calls for reference.

| step (provider) | time |
| --- | --- |
| `create` (instance RUNNING) | 8.7 s |
| `connect` on a fresh VM (boot to guest ready over SSH) | 16.6 s |
| `snapshot` (sync + instant snapshot READY) | 3.9 s; idempotent retry 0.8 s |
| `create_from_snapshot` from the instant snapshot (disk + instance RUNNING) | 9–10 s |
| `connect` to that clone | 17–20 s |
| clone ready end to end (instant path) | about 30 s |
| `delete` of a clone | 17–19 s |
| `delete` of the source with promotion (full first standard copy) | 157 s |
| `create_from_snapshot` from the standard copy, source gone | 42 s |
| stop + start (`suspend_filesystem` with `expected_revision`, `start`, reconnect) | 48 s |
| `delete_snapshot` | 5 s |

| step (raw REST) | time |
| --- | --- |
| instant snapshot, insert → READY | 2.3 s |
| disk from instant snapshot → READY | 2.2 s |
| standard snapshot from the instant snapshot → READY (first, full copy) | 145 s |
| disk from standard snapshot → usable (`RESTORING`; fully `READY` 0.2 s later) | 29 s |

Image build: 3 min with a prebuilt binary (builder boot 27 s, install 24 s, stop 18 s, image 111 s),
plus 100–155 s for a cold Docker build of the guest binary.

What this means:

* Capture is cheap (seconds) and the VM never stops. Clone latency is dominated by VM boot, not
  disk copy, as long as the instant snapshot is in the same zone and the disk type matches.
* The first standard snapshot is a full copy; later ones are incremental. A regional storage
  location near the zone is faster than a multi-region one. Disks restored from standard snapshots
  hydrate lazily, so first reads can be slower than from an instant snapshot.
* There is no way to clone memory on GCE. `pause` (`instances.suspend`) keeps RAM for the same
  VM only; cloning always cold-boots, about 30 s with this image.
* Keep the image minimal; every unit that starts at boot is paid on every create and clone.

## Lifecycle

| bruh | Compute Engine |
| --- | --- |
| `create` | ensure the network (`networks`/`subnetworks`/`firewalls.insert` only when absent), `disks.insert`/`instances.insert`, wait for RUNNING (guest readiness is checked by `connect`) |
| `delete` | wait for snapshot promotion, `instances.delete` (boot disk auto-deletes) |
| `pause` | `instances.suspend` (RAM saved, vCPU/RAM billing stops) |
| `suspend_filesystem` | `instances.stop` |
| `start` | `instances.resume` if SUSPENDED, `instances.start` if TERMINATED |
| `operation` | `zoneOperations.list` filtered by `clientOperationId` |
| `inspect_snapshot` | residency of the instant and standard snapshots |

Every mutation is a compare-and-swap on the `bruh-revision` label (`instances.setLabels` with the
current label fingerprint) before the GCE call, whose `requestId` is the operation ID, so a retried
mutation cannot be applied twice. Resources are owned by label (`bruh-provider`,
`bruh-request`): the provider never adopts or deletes anything lacking them.

## Live smoke test

Creates and deletes billable VMs, disks and snapshots; never part of `cargo test`.

```sh
GCE_PROJECT=my-project GCE_ZONE=europe-west1-b \
GCE_IMAGE=projects/my-project/global/images/family/bruh-sandbox \
GCE_SSH_KEY=/home/me/.config/bruh/gce-ssh \
GCE_SSH_SOURCE_RANGES=203.0.113.7/32 \
cargo run -p bruh-compute-gce --example gce_smoke
```

Optional: `GCE_MACHINE_TYPE` (default `e2-small`), `GCE_NETWORK` (default `bruh-sandboxes`), `GCE_SUBNETWORK`,
`GCE_SUBNET_RANGE`, `GCE_SSH_SOURCE_RANGES` (comma-separated; not needed with `GCE_IAP=1`), `GCE_IAP=1`, `GCE_EXTERNAL_IP=0`,
`GCE_SPOT=0`, `GCE_PROMOTION=eager`, `GCE_SNAPSHOT_LOCATION`,
`GCE_CREDENTIALS=application_default|gcloud|metadata|<service account key file>`.

It runs create → connect → exec/marker → instant snapshot (and its idempotent retry) → clones from
the instant snapshot → stop with a stale and a correct `expected_revision`, operation lookup, start and
reconnect → delete clones → delete the source (promotion) → clone again from the standard copy after the
source is gone → `delete_snapshot`, prints `PASS|FAIL` with seconds per step and a summary table, and
attempts every cleanup even after a failure. Request IDs are never reused: Compute Engine treats a
repeated `requestId` within its idempotency window as the same request, so re-creating a deleted
resource under the same ID can silently do nothing.

## Limitations

* No memory clone: restores cold-boot. `pause`/`suspend` preserve RAM for the same VM only.
* The guest agent adds the SSH user to `google-sudoers`: the login is root-equivalent.
* Instant snapshots are zonal and need the same disk type as the restored disk; cross-zone clones
  use the standard snapshot and are slower.
* The controller needs an external IP route or IAP to reach port 22.
* The network is shared and long-lived; the provider never removes it.
* Compute Engine bills a stopped VM's disk and a suspended VM's memory and disk; `delete` is the
  only way to stop all charges.
