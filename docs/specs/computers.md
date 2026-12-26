# Computers

Experimental. A computer is a tool execution target, not a claim of isolation.
Local, SSH and managed sandbox computers share the read/write/edit tool semantics.
Sandbox provisioning, supervision and its protocol are specified in
[Compute](compute.md). SSH protocol
and SFTP live outside core, using `russh` and `russh-sftp` (not an ssh subprocess).

## Inventory

`config.yaml` holds providers, never computers. `computer_providers` names
Docker, Substrate and `sandbox_host` templates ([Compute](compute.md)) and SSH
hosts:

```yaml
computer_providers:
  laptop:
    ssh:
      host: laptop
      user: alex
      cwd: /home/alex/project
```

An SSH provider is exactly one computer, named after the provider. It cannot
create, delete or snapshot sandboxes. Managed sandboxes are bruh-owned state, not
configuration: `compute.create` saves each one's name, provider, request ID and
frozen creation spec in `config.yaml.sandboxes.json` beside the config file, and
`compute.delete` removes it. A sandbox cannot take an SSH provider's name.

There is no `computers` config section. A config file that still has one loads;
the section is ignored, nothing in it is migrated, and the next config write drops
it. `local` is a reserved computer ID.

`await compute.list({})` inside `script` reports the inventory: `local`, every
SSH provider and every saved sandbox, each with its endpoint, working directory,
capabilities, whether the calling agent is attached to it, whether this session
has it connected, which agents are attached, and the last connection error.

## Attachment

Every agent, the root and each subagent, has exactly one execution target: `local`
until it calls `await compute.attach({computer})` inside `script`. From then on
every shell, file, Node filesystem and child-process call that agent makes runs on
that computer, whether or not the call names it. There is no choice among targets
and no fallback to the controller.
Local-only tools (browser, desktop, image
generation) are refused while a remote computer is attached. `compute.detach({})`
returns the agent to `local`; attaching another computer replaces the previous
attachment.

Attachments are per agent and independent. A subagent starts on `local` whatever
its creator is attached to, unless it was spawned with `computer` (below). Agents
may attach different computers or the same one. Agents attached to the same
computer share one connection, which closes once the last of them detaches or goes
away. Attaching connects on demand; a failed connection leaves the agent where it
was and is reported to it. It takes effect at once: the agent's next call, including
a later call in the same `script` or from a request snapshot taken before, runs on
the new target. Mounts and port forwards neither need nor change attachment.

Attachment lives in the session's process; its connection is never persisted:
nothing connects at startup or on resume, and session history never authorizes a
connection. Where the agent's calls run *is* journaled (an `Attached` fact,
[RFC 0035](../rfcs/0035-durable-execution.md)), committed with the first batch
after it changes: in practice with the result of the call that attached or
detached, so no call the model issued afterwards is journaled without it.
Replaying a journal (`Agent::recover`, `Agent::resume`, or switching a live
agent to another journal) puts the agent where the journal last recorded: on
`local` (detached) when it records `local`, and on a computer *attached, not
connected*,
exactly like an agent whose computer was revoked: its calls are refused, never
run on the controller in their place, until it attaches again or detaches. A
call it had issued and not started is answered by that refusal, which says it
did not run; a machine call it had started may have run there and is answered
as lost. A journal that records nothing (a new session, or one older than the
fact) leaves the agent where it is, and its next batch records that, except
that a cut-off turn being continued runs where it was issued: `local`. A local
background task whose spool proves it ran on the controller is still
reattached there, whatever the agent is attached to.

A computer is revoked when its sandbox is deleted, or when its SSH provider changes
or is removed. Revocation refuses
new calls, including calls from an older request snapshot; already accepted calls
and background tasks remain on their original target. An agent attached to a
revoked computer stays attached to it: its calls are refused, never run locally,
until it attaches again or detaches.

Tool definitions have an optional string `computer` argument, without an enum.
It only confirms the target: omitted or naming the agent's computer, the call runs
there; naming any other computer is refused with how to attach it, and a tool the
target does not support has its own error. Inventory and attachment never
rewrite tool descriptions or schemas. For ordinary routing, a remote target's
working directory overrides the session's. The local computer's directory is the
session's, and follows `:cd` ([context](context.md#changing-directory)).

`agents.spawn({computer, cwd})` starts an agent attached to that computer and
pinned there ([agents](agents.md#script-operations)). The computer must already be
connected in this session; spawning never creates a connection. A pinned agent
cannot detach or attach another computer; it may attach its own computer again
after a revocation. The pin is inherited and persisted independently of current
inventory, and is reauthorized when the agent is reopened. A same-target relative
`cwd` resolves against the creator's directory; switching targets uses the
selected computer's working directory, not a path from the creator's computer.
Remote resolution never consults the controller filesystem. Losing or replacing
the target is an error, never permission to fall back or use an SSHFS mount.
Node filesystem and structured child-process operations follow the same target;
where a remote implementation is unavailable they explicitly refuse with guidance
to the selected computer's shell/file tools. Local diff snapshots are permitted
only for filesystem routes that explicitly identify their paths as local;
remote or refusing routes never inspect same-named controller/SSHFS files for
diff presentation. Controller-side startup context,
skills, secrets and journal storage do not move to the selected target.

Results record the resolved computer in host-authored metadata, including for
`local`. The canonical result body is never
prefixed with `[computer: ID]`: raw file content and declared JSON remain exact.
Provenance survives immediate/deferred settlement, collection, journal replay and
UI transport; model request projection carries it separately from the body.
Frontends name a remote computer in the call's heading (`❯ ⌁devbox bash ls`),
both while it runs (from the call's `computer` argument) and once it finishes
(from metadata), and say nothing for the local one. Legacy textual tags may be
recognized only for old ordinary-text results without metadata, not stripped
from new raw content that happens to begin with that text.

## Indicator

Frontends say which computer the agent on screen is attached to, so nobody has
to infer it from its calls. It is read from the catalog, not from the
transcript: `compute.attach`, `compute.detach`, a spawn pin and a revocation
show as they happen, before the agent's next call. `local` shows nothing; a
remote computer shows as `⌁ID`, marked `connecting` while its connection is
being made and `disconnected` when it has none (revoked, or never connected in
this session), since that agent's calls are then refused rather than run locally.

The terminal shows the root's in the status bar in place of the session's
directory (`name · ⌁devbox:/workspace`), and a viewed agent's in the row above
the prompt (`⇄ viewing tests ⌁devbox (idle) · …`). The web UI shows the viewed
agent's, the root's included, in its top bar as a server icon and the
computer's name, with its endpoint and working directory on hover. A daemon publishes each agent's on the `Watch`
stream (`AgentStatus.execution`, absent for `local`), which the terminal and
the browser both read. The catalog bumps a change
counter on every attachment and connection change; a frontend rereads it then.

## SSH

SSH requires an explicit user and hostname, optional port, private key and
known-hosts path, and optional absolute remote working directory (default: the
remote home directory). Host keys must already be trusted in known_hosts; unknown
or changed keys are refused. Authentication uses an explicit private key, or the local SSH agent followed by
standard unencrypted key files (`id_ed25519`, `id_ecdsa`, `id_rsa`). Password prompts, automatic host-key acceptance, agent
forwarding, OpenSSH config aliases/ProxyJump and Docker composition are not part
of this first backend. No credentials or local environment are copied remotely.

Before a new operation, a closed SSH session is reconnected using the same
credentials, host-key checks and resolved working directory. Concurrent callers
share one reconnect attempt at a time. Failed operations are never replayed:
a disconnect during a command or file write leaves its outcome uncertain. A
failed reconnect is reported to the caller; a later operation may try again.

Files use SFTP. Edits validate all replacements before writing, using the same
algorithm as local edits. This is not a cross-client compare-and-swap transaction.
Like local writes, an interrupted transfer may leave a partial write; a connection
failure is not proof that nothing changed. Validation failures write nothing.
Commands use remote bash in the target working directory, with closed stdin and
bounded captured output. A remote Python 3 supervisor owns a new process group;
its stdin is a lifetime lease. EOF (including cancellation/disconnection) or the
requested deadline kills that group. Deliberately detached processes are outside
this guarantee. The SSH computer requires Python 3 and bash for execution.

Browser and desktop currently support only the local computer.
They must never silently run locally when a remote target was requested. MCP tools
remain independently configured external services, not computer-routed tools.
Skills and startup instructions remain controller-side and are identified as such;
remote project instructions are not automatically discovered in this first slice.
A remote agent loads controller-global instructions only, never controller
project instructions discovered by interpreting its remote working directory
as a local path.
Controller-side provider authentication and session persistence remain local.

## Provider seam

Core's `Computer` trait supplies filesystem and command operations. The native
computer catalog attaches agents through `Connector` implementations; a
connector returns a backend and an absolute working directory. SSH is one such
connector, not a special case inside the file tools. Local bash keeps its existing
native elevation and lazy PATH support. Browser/desktop adapters remain local-only
in this slice rather than pretending SSH alone supplies a graphical session.

SSH providers arrive through the shared validated config hub and file watcher. A
changed or removed SSH provider revokes its connection without restart; unchanged
entries keep theirs, including on unrelated config updates. A revoked computer's
connection attempt in progress is cancelled and cannot publish. Invalid config
retains the last-known-good state. Shutdown revokes the catalog and cancels its
connection attempts. Relative `identity_file` and `known_hosts` paths resolve
beside config.yaml, not on the target. Remote `cwd` must be absolute. Use actual
paths rather than `~` in YAML.
