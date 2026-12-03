# RFC 0027 — A Firecracker microVM runtime for bruh-sandbox-hostd

**Status:** implemented in
[`bruh-sandbox-hostd`](../../crates/sandbox-hostd/README.md#firecracker-runtime)
and `bruh-sandbox-guestd`; the host-side design of record is that README.
Cold boot, filesystem snapshots and process-preserving memory clones have been
exercised live. A custom Linux 6.1 kernel brought a K3s node to Ready; scheduled
pods, Services and in-cluster DNS have **not** passed end-to-end verification.
This is not yet a verified Kubernetes backend.
Extends [RFC 0025](0025-runsc-compute.md) (storage, lifecycle) and
[RFC 0026](0026-sandbox-api.md) (the API) without changing either contract.

## Why

gVisor's Sentry is not Linux. Docker works inside it, Kubernetes does not:
kubelet refuses to start on read-only or missing `kernel/vm/key` sysctls, nested
cgroup CPU and memory limits are reported but not enforced, and netfilter is a
subset (legacy iptables only, no `addrtype`, no nftables). runsc's KVM platform
does not change that; it still runs the Sentry. Agents that need a real cluster,
real cgroups or the full firewall need a real Linux guest kernel — while keeping
everything else hostd gives them: the same API, lifecycle, Btrfs snapshots,
clones, FULL networking and guest protocol.

## Decision

Add a second implementation of hostd's `RuntimeOps` seam: **Firecracker**, run
under its **jailer**. A host enables it with a `firecracker` object in its
config; `runtime` (`"gvisor"` or `"firecracker"`) picks the host's default, and
the `Runtime` enum in `SandboxSpec.runtime` (`RUNTIME_GVISOR`,
`RUNTIME_FIRECRACKER`) picks per sandbox (`HostCapabilities.runtimes` lists what
the host offers, default first). It is a general per-sandbox choice, not a
Kubernetes switch: gVisor is the light, fast default; Firecracker is for
serious work (Kubernetes, kernel features, heavy builds). The record keeps the
effective runtime (`Sandbox.runtime`, and `Snapshot.runtime` for what was
captured from it); every later launch, pause and teardown goes to that
backend.

Unchanged: the catalog, lifecycle states and their durability, admission and
the guest fence, `GuestService` and its proxy, the storage profile
(`btrfs-snapshot-v1`), live snapshots (guest `sync`, freeze, Btrfs snapshot,
thaw), FULL networking's addressing, firewall and layer-2 pinning.

### Storage: an ext4 image inside the working set

Firecracker has no virtio-fs, only virtio-blk. The working set (a Btrfs
subvolume) therefore carries a sparse ext4 image, `bundle/disk.ext4`, beside
`bundle/rootfs`. At the first Firecracker reservation of an image, hostd builds
and seals a cached Firecracker base using `mkfs.ext4 -d` (no mount, no loop
device); subsequent creates clone that base. The image is the sandbox's root
filesystem and the directory is a stale copy of the image's base. A checkpoint
is still a read-only snapshot of the subvolume and a clone a writable snapshot
of a checkpoint: Btrfs shares the image's unchanged extents. Per-sandbox
`Resources.disk_bytes` freezes the root disk capacity at reservation; the host's
`firecracker.disk_bytes` supplies the image default. Filesystem clones can grow
but never shrink; memory restores preserve the device size exactly. The hostd
README specifies snapshot inheritance and legacy metadata handling. guestd grows
ext4 online at cold boot and trims it every ten minutes and before shutdown.
Discard punches holes in the image, reclaiming blocks not shared by a snapshot.

A live filesystem snapshot uses guest `sync` and `FIFREEZE`, pauses the vCPUs,
snapshots the subvolume, resumes the vCPUs and thaws the root. An already paused
VM's filesystem snapshot is crash-consistent. The default is Firecracker's
`cache_type: Unsafe`: guest flushes reach the host page cache, **not stable
storage**, so guest `fsync` is not a host-power-loss durability guarantee.
`writeback: true` selects `Writeback`, making guest flushes sync the image too,
at a latency cost. Btrfs snapshot writeback and hostd's checkpoint publication
provide checkpoint consistency; neither cache mode promises survival of a
checkpoint operation interrupted before durable publication.

The conversion is one-way: a Firecracker generation cannot start under runsc
(refused at reserve; launch refuses a working set with an image). A gVisor
filesystem generation can upgrade to Firecracker; its first launch pays for
building the missing image from its rootfs tree.

### Boot: sealed kernel, guestd as `/init`, a config drive

- **Kernel**: an uncompressed `vmlinux` from the host config, sealed by digest
  into the data directory at startup.
- **initramfs**: built by hostd from the sealed guestd asset: `/init` (guestd)
  and `/dev/console`. guestd recognises PID 1 started as `/init`.
- **Config drive**: a second, read-only virtio-blk drive holding
  `BRUH-BOOT-V1\n` and a JSON `BootConfig` (environment, hostname, address,
  DNS, Docker, ports) — the kernel command line is too small for an image's
  environment. Its type is shared by both daemons (`bruh_sandbox_api::vm`).
- guestd mounts the root drive, copies itself to a read-only tmpfs at
  `/opt/bruh`, moves the root, mounts `/proc`, `/sys`, cgroup2, `/dev`,
  tmpfs `/run`, `/run/bruh`, `/tmp`, configures `lo`, `eth0` and the routes,
  binds generated `/etc/hosts` and `/etc/resolv.conf` from `/run`, then runs the same supervisor as under runsc
  (`init`): commands run as UID 1000, dockerd optional. On exit it syncs,
  remounts the root read-only and reboots, which ends Firecracker.

### Guest connection: vsock

`serve --vsock 1024` listens on `AF_VSOCK`. Firecracker exposes guest ports
through one Unix socket in the jail (`CONNECT 1024\n` → `OK …\n`); hostd's
connector dials it instead of `runsc exec … connect`. Readiness is a guest-to-host
notification on port 1026: `serve` signals init once ready (Docker included),
and init connects and writes `R`. Port 1025 is init's control port: `shutdown`
asks it to stop cleanly; Ctrl-Alt-Del through the API and then `cgroup.kill` are
the fallbacks. `freeze` holds the root frozen until `thaw`, disconnect or a
bounded timeout; `reconfigure` gives a restored clone its new identity.

### Network: a tap on the existing bridge

FULL creates a persistent tap `bsbh…` owned by the jail's UID as an isolated
port of `bruh-sb0`, with the same name, MAC, FDB, neighbour and nftables
pinning as a veth. Firecracker gives the guest the incarnation's MAC; guestd
sets the leased address. Nothing in the firewall changes. NONE has no NIC.

### Isolation and limits

The jailer chroots Firecracker (into the incarnation's private bundle), puts
it in new mount and PID namespaces and drops to a dedicated UID/GID; Firecracker
adds its seccomp filters. hostd creates the incarnation's cgroup (`cpu.max`,
request-derived `cpu.weight`, `memory.max` = guest RAM plus a VMM allowance,
`memory.low` = memory request plus that allowance, `memory.swap.max=0`,
`memory.oom.group=1`, `pids.max` for the VMM's threads) and the jailer joins it
before it runs. Requests default to their limits; there is no per-VM
`memory.high`. The opt-in aggregate sandbox pool keeps runtime cgroups beneath
`pool/`, separate from the manager. Recovery accepts the recorded original
placement across a pool toggle, without migrating resident VMs, and refuses
ambiguous duplicates.

The disk, kernel and initramfs are bind-mounted into the jail inside the
jailer's own mount namespace, so no host mount outlives the VM. vCPUs:
`ceil(cpu_millis/1000)` (at most 32), throttled by `cpu.max`. `pids_limit` does
not reach guest processes, which are not host processes. Demand-backed guest
RAM does not imply automatic reclamation of guest page cache. The opt-in
balloon controller and its fresh guest telemetry, lifecycle ownership and
conservative policy are specified in the hostd README ("Balloon policy").
Free-page reporting is not configured. Memory protection, ballooning and host
pool caps do not make arbitrary overcommit safe.

### Memory suspension and clones

`SUSPEND_MODE_MEMORY` drains guest admission (`Hold`), pauses the VM and saves
VM state plus a sparse **diff** memory file in `bundle/vm/`, then kills the VMM
and checkpoints the working set. A freshly booted VM saves the pages dirtied
since boot; a restored VM's diff is merged onto its previous memory by
`FICLONE` and `FICLONERANGE`, never a full byte copy. Disk and memory are sealed
in the same subvolume snapshot. Guest RAM is not compressed by hostd.

A start or clone loads that snapshot in a new jailed VMM. Firecracker privately
maps the saved memory and faults pages in on demand. Processes survive; guestd
reconfigures hostname, `/etc/hosts`, MAC, address, routes, DNS and wall clock.
The `/run` files behind the read-only hosts/DNS bind mounts are rewritten in
place so the mounts retain the updated inodes. Firecracker's VM generation ID
lets the guest kernel reseed its RNG. Vsock connections reconnect; external TCP
sessions do not survive. Memory clones inherit the source's machine resources,
network mode and Docker configuration; incompatible resource requests fail.
A memory checkpoint is restored as memory, not silently cold-booted.

Observed in the development VM: a warm process-preserving clone took about
190 ms, then a first command about 49 ms; snapshotting an already suspended
sandbox took 12–18 ms. The live-freeze phase alone took 67–125 ms. These are
observations, not guarantees: total live snapshot latency has **not** been
shown below 100 ms.

## Remaining work

Complete Kubernetes verification with a scheduled pod, Service traffic and
in-cluster DNS. A suitable built-in guest kernel remains operator-supplied;
Firecracker's generic CI kernels lack required netfilter/overlay options.
Per-VM UIDs and gVisor memory suspension are not implemented. Broader host
pressure/admission policy is separate from the Firecracker snapshot mechanism.

## Alternatives

- **virtio-fs over the rootfs directory** (Cloud Hypervisor, QEMU): no image
  conversion, but not Firecracker, and a host daemon (virtiofsd) per VM.
- **Kata Containers**: brings containerd and a shim stack hostd deliberately
  avoids (RFC 0025).
- **runsc with `--platform=kvm`**: faster syscalls, still the Sentry.
- **Privileged Docker**: shares the host kernel; not isolation.
