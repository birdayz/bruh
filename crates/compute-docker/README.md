# Docker process ownership

Mounts and port forwards hold independently opened shared access leases; deletion
holds an exclusive lease, and each mount has an exclusive mount-slot lease.
`mount::Lease` is not cloneable and explicitly unlocks on drop. Closing a file
alone would leave its flock held while a forked child retained the same open-file
description before exec, extending access beyond the actual owner's lifetime.

Lifecycle commands and setup probes share `docker::command_output`. It retries
only a failed **spawn** with `ETXTBSY`, at most four attempts with 10/20/40 ms
backoff. This handles transient executable writer locks, including descriptors
briefly inherited by another process. Other spawn errors are returned immediately.
Once a child starts, its exit status, output errors and timeout are never retried:
a failed observation does not prove that a Docker daemon operation had no effects.

Every lifecycle command is bounded at 120 s, including a snapshot's
`container commit --pause=true`, which holds a running sandbox paused while it
runs. A paused guest answers no HTTP/2 pings, so the guest bridge
(`docker exec … bruh-sandbox-guestd connect`) waits 140 s for a pong (the
commit bound plus the usual 20 s) rather than 20 s: calls in flight during a
snapshot stall for the pause instead of failing. A bridge that goes silent for
another reason, such as a lost remote Docker context, is given up after the
same 10 s ping interval plus 140 s.

TCP port forwards use the call-owned Python broker inside the sandbox. Its
port-only destination tries numeric IPv4 loopback `127.0.0.1` first and then
IPv6 loopback `::1` on failure, without DNS. Both attempts share one 10-second
connection deadline, so an IPv6-only development server is reachable without
changing the preferred IPv4 destination. SFTP mode is unchanged.

Offline regressions include a held-pre-exec fork barrier for lease release and
injected spawn errors that verify bounded recovery and exactly one command effect.
