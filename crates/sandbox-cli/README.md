# bruh sandbox

The `sandbox` subcommand of `bruh` is a direct client of the sandbox API of
[RFC 0026](../../docs/rfcs/0026-sandbox-api.md): it drives a
`bruh-sandbox-hostd` host and the guests of its sandboxes, with no bruh
configuration, session or agent.

```sh
just install                              # installs `bruh`, including `bruh sandbox`
```

## Mount a sandbox locally

```sh
bruh sandbox mount dev ~/mnt/dev
bruh sandbox --host 'ssh://user@vm-host' mount dev:/workspace ~/mnt/dev --read-write --background
bruh sandbox umount ~/mnt/dev
```

`dev` is a sandbox ID or name; omitting `:/path` selects `/workspace`. The mount
appears on your workstation, read-only unless `--read-write` is explicit. The
foreground command owns the bridge until Ctrl-C; `--background` returns only
after it is mounted. `umount` ends either form. Install SSHFS/FUSE locally and
use an image containing an SFTP server; no agent, tool call or script is needed.
The [Behaviour](#behaviour) section covers cleanup and mount hardening.

## Connecting

- `--host SOCKET` (or `BRUH_SANDBOX_HOST`; a path or `unix:///path`; default
  `/run/bruh-sandbox/hostd.sock`). The socket must be served by root; anything
  else bound at that path is refused. Being allowed to connect is up to the
  host (`allowed_uid` in `/etc/bruh/sandbox-hostd.json`).
- `--host ssh://[user@]host[:port]` reaches a host on another machine: each
  connection runs `ssh -o BatchMode=yes -o ServerAliveInterval=15 -o
  ServerAliveCountMax=3 -T -e none [-p port] -- [user@]host 'bruh sandbox
  dial-stdio'` (the remote command is one argument, split by the remote
  shell) and speaks the API over its stdio, as Docker's SSH
  contexts do. Your SSH configuration, agent and `known_hosts` apply; an
  unknown host key fails. ssh's own error ("Permission denied", "Host key
  verification failed") is the error shown. `--remote-command` (or
  `BRUH_SANDBOX_REMOTE_COMMAND`) replaces `bruh sandbox` where it is not on the
  SSH user's `PATH` there, e.g. `~/bin/bruh sandbox`. The remote side,
  `bruh sandbox dial-stdio [--host SOCKET]`, connects to the host socket on its
  machine (refusing one not served by root) and relays bytes both ways; the
  host then sees the SSH user's UID. A command prefix containing spaces in its
  executable path must quote that path for the remote shell, e.g.
  `--remote-command "'/opt/bruh tools/bruh' sandbox"`.
- `--guest SOCKET` talks to one guest daemon directly (inside a sandbox:
  `/run/bruh/guest.sock`). Only `exec`, `shell`, `cp`, `mkdir`, `guest`,
  `port-forward` and `mount` work then, and they take no sandbox argument; a
  sandbox path is written `:/path`. `exec`'s first word is then the command,
  and everything after it belongs to the command (`exec grep -i x`), as after
  the sandbox through a host. `umount` needs neither.

Through a host, `exec`, `shell`, `cp`, `mkdir`, `guest`, `port-forward` and
`mount` go through the host's `GuestService` proxy, routed by the
`bruh-sandbox-id` header. Every connection sends HTTP/2 keepalive pings (every
10 s, given up after 20 s unanswered), so a peer that went silent — a laptop
that slept under `ssh://`, a lost network — fails the calls on it instead of
hanging them, and the next call connects again.

### Shell quoting (including fish)

Run `bruh sandbox` on your workstation with `--host ssh://...`; do not wrap it
in another `ssh host ...` command. The SSH transport runs only `dial-stdio` on
that host. `exec --shell` sends one command string to **Bash inside the sandbox**,
regardless of whether your local shell is fish, Bash or another shell.

Single-quote the entire command string locally. Keep sandbox variables, command
substitutions, pipes and redirects inside those quotes:

```sh
bruh sandbox --host 'ssh://user@vm-host' exec dev --shell 'printf "%s\n" "$HOME" "$(id -u)"; df -h "$TMPDIR"'
bruh sandbox --host 'ssh://user@vm-host' exec dev --shell 'git status --short | tee /workspace/git-status.txt'
```

Here `$HOME`, `$(id -u)`, the pipe and the output file all belong to the sandbox.
Double quotes around the outer command string would let your local shell expand
variables or substitutions first; an unquoted pipe or redirect runs locally.
For a command that needs no shell syntax, prefer argv instead:

```sh
bruh sandbox --host 'ssh://user@vm-host' exec dev -- printf '%s\n' 'literal $HOME'
```

## Output

Text is quiet: `key  value` lines for one object, aligned columns for lists,
nothing for deletes and empty lists. `--json` prints the response message in
protobuf JSON (camelCase fields, enum names, 64-bit integers as strings), so
`bruh sandbox --json get dev | jq -r .sandbox.state` works.

Errors print the Connect code and message — `bruh sandbox: not_found: no
sandbox "dev"` — and exit 1. `host --check` also exits 1 when the probe failed.
A failed `pause`/`start`/`suspend` names its operation ID: the CLI generates a
request ID when `--request-id` is absent, so the outcome of a call that timed
out can still be looked up with `operation get`.

## Live resource and process view (`top`)

```sh
bruh sandbox top                          # all sandboxes, refreshed every 2s
bruh sandbox top dev                      # one sandbox: host cgroup/VMM + guest processes
bruh sandbox top [dev] --once [--json]    # one ~250ms rate sample and exit
```

`top` always reads the pool and sandbox cgroups (CPU usage and throttle %, RSS,
`memory.events`, PSI, disk I/O) and Firecracker VMM state (`R`/`S`/`D`, balloon
size) on the host through `HostService.Top`, which never contacts a guest. When
a single running sandbox is named (or `--guest` is used), the client also probes
the guest under a 2-second deadline for load average, guest CPU (`user`/`sys`/
`iowait`/`steal`), guest memory/faults, root disk capacity and I/O, and top
processes. If the guest is stalled, the host metrics still print and the guest
section reports that the guest did not respond.

## Names and UUIDs

Every `create` requires a nonempty `--name`, including `create --reserve-only`
and retries with `--id`. The immutable name must be unique among live sandboxes
on that host, including reservations and sandboxes still being deleted; it is
reusable only after deletion finishes. A duplicate name is an `already_exists`
error, not permission to adopt an existing sandbox.

The UUID remains the durable identity. Without `--id`, the CLI leaves the ID
unset for the host to generate; `--id UUID` chooses the reservation/retry identity
and is forwarded unchanged. Reuse that UUID and the same name for retries.
Existing unnamed sandboxes remain accessible by UUID.

```sh
bruh sandbox create --name dev --reserve-only --id 7d9d6c1e-1111-4222-8333-444455556666
bruh sandbox create --name dev --id 7d9d6c1e-1111-4222-8333-444455556666
```

## Choose a runtime

`bruh sandbox host` lists the runtimes the selected host actually offers:

```sh
bruh sandbox host
bruh sandbox create --name quick --image debian:13 --runtime gvisor
bruh sandbox create --name large --image debian:13 --runtime firecracker --cpu 4000 --memory 8G --disk 128G
```

`gvisor` is light and fast to start. `firecracker` is a microVM with a real Linux
kernel for Kubernetes, kernel features and heavier work that needs VM semantics;
set CPU/RAM limits for that workload separately. Omitting `--runtime` selects the
host's advertised default (normally gVisor). An explicit unavailable runtime is an
error, never a request to fall back to another one.

The effective runtime is frozen at reservation and shown by `get`/`list`. Retrying
creation or cold-starting an existing sandbox does not change it. A snapshot of a
gVisor filesystem may be cloned into a new Firecracker sandbox with
`create --from-snapshot ID --runtime firecracker`; a Firecracker snapshot cannot
be downgraded to gVisor. Filesystem-only snapshots retain files, not running
processes. Where the host offers Firecracker memory suspension, `suspend --memory`
keeps a warm checkpoint; snapshots of that state require the source's runtime,
effective CPU/RAM limits and requests, network and Docker settings when cloning.
This is a conservative compatibility policy, not a claim that every setting is
part of VM memory layout.

## Root disk capacity

`create --disk 128G` chooses a 128 GiB root disk independently of `--memory`.
The selected host must advertise `disk_size`, and the runtime must be
Firecracker. Values must be at least 1 GiB, 4 KiB aligned, and fit a signed
64-bit byte count; `K/M/G/T` suffixes use powers of 1024. Unsupported runtimes
and older hosts fail explicitly rather than ignoring the request.

Omission uses the host default for an image or inherits a snapshot's disk
capacity. A filesystem clone can request a larger disk, but cannot shrink the
source; a memory clone preserves its exact disk capacity. The effective size is
shown by `get` and frozen at reservation: retrying create does not resize an
existing sandbox. Sparse capacity is not all allocated upfront and is not a
host disk-space reservation. This option does not implement live resizing.

## Resource requests and burst limits

`--cpu` is a CPU burst cap in millicpu (`1000` = one CPU); `--memory` is a hard
memory cap. `--cpu-request` and `--memory-request` set admission-accounting
baselines separately from those caps:

```sh
bruh sandbox host   # must advertise resource_requests for explicit baselines
bruh sandbox create --name burst --cpu 4000 --cpu-request 500 --memory 4G --memory-request 512M
```

Requests must be positive and no greater than the corresponding effective cap.
Omitted requests default to the effective caps, preserving bounded admission for
existing commands. Memory-snapshot clones are the exception: omitted requests
inherit the source's baseline, not its cap, and all effective resources must match
the source. Omitted or zero caps use the host's defaults (or the source's settings
for a memory-snapshot clone); the host validates requests against those resolved
caps. Memory requests use the same byte-size parser as `--memory` (`512M`, `4G`,
`4GiB`). Requests and caps are frozen at reservation and retained by inventory;
`get` shows the effective values, falling back to the saved spec for older hosts.
`--json get`/`list` retain the original `spec.resources` and resolved
`effectiveResources`, including `cpuRequestMillis` and `memoryRequestBytes`.

Explicit requests require the selected host to advertise `resource_requests`,
which means its operator has configured an active resource pool. The CLI checks
that capability before either creating or reserving a sandbox. `host` also shows
the pool's budgets, active request/limit sums (including runtime overhead), and
minimum available-memory floor. Unsupported hosts refuse explicit baselines;
they are never silently ignored or used to fall back
to a different runtime. Choosing `--runtime` remains independent of CPU/RAM sizing.

A pool admits baselines while allowing the sum of burst caps to exceed its
capacity. CPU requests determine relative scheduling weight under contention;
idle capacity can be used up to the cap. Memory is allocated on demand up to its
hard cap: a request is not preallocated RAM or an unconditional resident-memory
guarantee. Aggregate pool containment protects host headroom; under pressure,
sandbox workloads may be reclaimed or terminated, and new starts may be refused.
Paused sandboxes retain their baseline; suspended ones release it and must pass
admission again when started. Overbooking does not make every sandbox's full cap
simultaneously available. See the [host resource-pool documentation](../sandbox-hostd/README.md)
for configuration and runtime-specific containment/reclamation limits.

## Examples

The minimal `debian:13` examples below do not include development tools or an
SFTP server. For Git, curl, mounts and disk-backed build temporary files, use the
[development image](../sandbox-guestd/README.md#development-images). The dedicated
DinD derivative also installs `dockerd`, the Docker client and `iptables`;
`--docker` does not install them into a minimal image.

```sh
bruh sandbox host --check
bruh sandbox create --name dev --image debian:13 --cpu 2000 --memory 4G --label team=infra
bruh sandbox create --name web --image debian:13 --network full   # outbound IPv4, if the host offers it
bruh sandbox list --label team=infra
bruh sandbox exec dev -- uname -a                # exits with the remote exit code
bruh sandbox exec dev --cwd /tmp --env A=1 --timeout 30s -- make test
bruh sandbox exec dev --shell 'ls | wc -l'
tar c src | bruh sandbox exec -i dev -- tar x -C /workspace
bruh sandbox shell dev                           # exec -it bash -l
bruh sandbox cp ./build.log dev:/workspace/      # a trailing / keeps the name
bruh sandbox cp dev:/workspace/out.tar - | tar t
bruh sandbox mkdir dev /workspace/a/b -p
bruh sandbox suspend dev --expected-revision 4
bruh sandbox snapshot create dev base
bruh sandbox create --name dev2 --from-snapshot base
bruh sandbox operation get 7d9d6c1e-1111-4222-8333-444455556666
bruh sandbox delete dev
bruh sandbox --guest /run/bruh/guest.sock exec -- id

export BRUH_SANDBOX_HOST=ssh://user@vm-host   # everything above, from a laptop
bruh sandbox create --name dind --image docker-daemon:bruh-sandbox-dind:dev \
    --network full --memory 4G --docker   # disk-backed store; needs host docker_daemon_images: true
bruh sandbox snapshot create dev live              # running sandboxes too, where offered
bruh sandbox port-forward dev 8080:8000 0:5432     # 0 picks a port; prints each; Ctrl-C ends
bruh sandbox mount dev ~/mnt/dev                   # read-only; foreground until Ctrl-C
bruh sandbox mount dev:/workspace/src ~/mnt/src --read-write --background
bruh sandbox umount ~/mnt/src
```

## Behaviour

- Lifecycle commands persist desired execution and may return before the runtime
  converges. Text and JSON preserve the exact operation disposition: `accepted`,
  `converged`, `failed` or `superseded`. Create, pause, start, suspend and delete
  exit **2** when an operation remains accepted/unknown, **1** for failure or
  supersession, and **0** for convergence. A pending command is not rolled back;
  inspect `operation get ID` and `get SB` rather than issuing a new intent.
- `get`, `list` and `top` distinguish desired execution, observed phase and
  `Ready` True/False/Unknown. Matching `observed_generation` alone is not Ready.
  `generation` changes with the durable execution/suspension target; `revision`
  is an independent CAS epoch advanced by each accepted command, even a no-op
  fresh verification. Status publication changes neither counter. Paused or
  suspended may converge without workload readiness. Reads, exec, attachment,
  forwarding and mounts never implicitly start or change desired execution.
- Rolling upgrades: an old daemon without structured status is displayed with
  **Ready unknown**, not healthy Running. Legacy synchronous responses without
  operations keep their historical command exit behavior, but are not proof of
  structured readiness. `top` probes a routed guest only when current Ready is
  proven. Upgrade daemon and clients together; the new bruh compute provider
  intentionally refuses create/connect/forward/mount admission against a host
  that cannot supply current generation/incarnation-bound readiness.

- `exec` without `-i`/`-t` uses `Run` (stdin empty; works over HTTP/1.1).
  `-i` streams stdin through `Exec` and half-closes it at end of file. `-t`
  requests a pseudo-terminal sized like the local one (80×24 when stdin is not a
  terminal; stderr is then merged into stdout). With `-it` on a terminal, the
  terminal goes into raw mode, so Ctrl-C and every other key reach the remote
  process; `SIGWINCH` becomes a resize. The terminal is restored on every way
  out, before any note is printed. Outside raw mode, `SIGINT`, `SIGTERM` and
  `SIGHUP` received during `-i`/`-t` are forwarded to the remote process group.
  Once stdin has ended nothing more can be sent (the half-close is the end of
  file), so such a signal then abandons the call instead, which kills the
  remote process, and the exit code is 128 + that signal; resizes are no
  longer passed on either. The exit code is the remote one: 128 + signal when killed, 137 after
  `--timeout` (with a note on stderr).
- `cp` copies one regular file in 64 KiB chunks; directories are not
  supported (v1). Uploads keep the local permission bits for a new file; the
  guest replaces the destination atomically when the upload completes, and a
  failing local read cancels the upload instead of completing it. Downloads go
  to a temporary file beside the destination, renamed over it on success and
  removed otherwise; an existing destination keeps its permissions. `-p` creates
  missing parents of a sandbox destination. Sandbox-to-sandbox copies are not
  supported; pipe through `-`.
- `create --network none|full` sets the sandbox's network mode; without it the
  host's default (none: loopback only) applies. `full` (outbound IPv4) works
  only where `host` lists it under `network`. Sandbox text output shows the
  mode, `none` when unspecified.
- `port-forward SB [ADDR:]LOCAL:REMOTE...` listens on ADDR (default
  `127.0.0.1`) and opens one `GuestService.Connect` using the guest's default
  loopback selection: IPv4 first, then IPv6 if IPv4 refuses the connection.
  Thus an IPv6-only `[::1]:REMOTE` service works too. Each accepted connection
  carries bytes both ways. The local end
  of file is passed on as a half-close and replies still arrive; the remote end
  closes the local connection, even if the local client keeps its write side
  open (nothing it sends could arrive). A refused port closes the local connection and
  is reported on stderr; the listeners keep running until Ctrl-C.
- `mount SB[:PATH] MOUNTPOINT` (PATH defaults to `/workspace`) runs `sshfs -f -o
  passive,contain_symlinks,nodev,nosuid,noexec,default_permissions,dir_cache=no,entry_timeout=0,attr_timeout=0,negative_timeout=0,uid=…,gid=…,fsname=bruh-sandbox:SB:PATH,ro|rw`
  (the builder bruh's own mounts use: the sandbox's symlinks stay inside the
  mount, its files cannot be devices, setuid or run, everything is yours and
  nothing is cached) with its stdin and stdout bridged to an interactive `Exec`
  of the image's SFTP server: `/usr/lib/openssh/sftp-server`,
  `/usr/lib/ssh/sftp-server`, `/usr/libexec/openssh/sftp-server`,
  `/usr/libexec/sftp-server`, `/usr/lib/sftp-server` or `sftp-server` on its
  `PATH`, started with `-d PATH` and, read-only, `-R`. It needs sshfs here and an
  SFTP server in the image. MOUNTPOINT must be an empty directory of yours that
  nobody else can write (created, mode 0700, if missing), with nothing mounted
  on it. In the foreground it lasts as long as the mount: Ctrl-C unmounts (a
  busy mount, with a shell or an open file in it, is reported and sshfs
  stopped, which detaches it lazily), and a bridge that ends (the sandbox went
  away) leaves no stale mount.
  `--background` starts the same command in a session of its own, shows what it
  prints until the mount appears, and returns then, printing its PID; a mount
  not ready within 60 s is stopped. `umount` runs `fusermount3 -u` (else
  `fusermount -u`).
- `create --docker [--docker-storage SIZE]` runs a Docker engine inside the
  sandbox (`DOCKER_HOST` is set for commands); the host rejects it without
  `--network full` or when `host` does not list `docker`. It requires an image
  containing `dockerd` and `iptables`, such as `bruh-sandbox-dind:dev`. This is
  the sandbox's own engine, not a mounted host socket. With zero or omitted
  `--docker-storage`, `/var/lib/docker` is on the root filesystem: it persists
  across cold starts and is included in filesystem snapshots. Live capture is
  crash-consistent, not an application-consistent backup; it keeps disk state,
  not running processes. Stop or quiesce workloads when they require it.
  A nonzero size explicitly opts into a RAM-backed tmpfs store instead, at least
  64 MiB and no larger than the sandbox's memory limit. It counts against RAM,
  is excluded from snapshots and is empty after a cold start.
- Under `bruh-sandbox-hostd`, `/tmp` is a separate disk-backed temporary mount
  for each runtime incarnation, excluded from snapshots and reset on cold start.
  `/var/tmp` belongs to the root filesystem, persists and is snapshotted. The
  development image sets `TMPDIR=/var/tmp` for build temporary files.
- `SB:/path` is a sandbox path only when no `/` precedes the colon and an
  absolute path follows it: `./a:b` and `/tmp/a:b` are local.
- `--memory` and `--memory-request` take bytes or K/M/G/T suffixes in powers of
  1024 (`512M`, `4G`, `4GiB`); `--timeout` takes `500ms`, `30s`, `5m`, `1h` or
  plain seconds.

## Compatibility

The supported user interface is `bruh sandbox ...`. New installs also keep a
temporary `bruh-sandbox` launcher that execs the sibling `bruh sandbox`, so old
SSH hosts and explicit `remote_command` values in frozen computer records keep
working. Existing custom remote command strings are never rewritten. New
connections default to `bruh sandbox dial-stdio`; on a not-yet-upgraded remote
host, select `--remote-command bruh-sandbox` explicitly.

## Tests

`cargo test -p bruh-sandbox-cli` runs the commands against an in-process fake
host (all host services and the `GuestService` proxy) on a temporary Unix
socket; no root and no network. `cargo test -p bruh-cli --test sandbox` covers
the shipped entrypoint, help, passthrough and guest exit codes.
`sh crates/sandbox-cli/tests/launcher.sh` checks the compatibility launcher's
argument forwarding and exit status with a local stand-in, including an
installation path containing spaces.
