# Sandbox host desired execution controller

The local host is a durable, level-triggered controller, not an RPC-driven state
machine. `SandboxRecord` separates desired execution (`reserved`, `running`,
`paused`, `suspended`, `deleted`) and its monotonically increasing `generation`
from observed state, incarnation and working-set identities. `generation` changes
only when desired execution or suspension mode changes. `revision` is an
independent compare-and-swap epoch advanced by every accepted command, including
a no-op command requesting fresh verification; status updates change neither.
`status_version` advances on meaningful status publication, not reads;
`observed_generation` identifies
the desired generation evaluated by that observation. Equality with `generation`
is not readiness or convergence: phase and conditions must also be checked. Neither
runtime observation nor guest/read/attach/exec calls change desired execution.

The public API stores the durable target in `Sandbox.spec.execution` and the
counter in `Sandbox.generation`. `Sandbox.status` contains `observed_generation`,
`status_version`, observed `phase`, `observed_at`, `incarnation_id` and structured
conditions. A `Ready` condition is True, False or Unknown and carries a reason,
message, generation, incarnation and transition timestamp. True requires a
verified Running incarnation and its guest readiness at that generation; desired
Running, a live process alone, or a matching generation is insufficient. Paused
or suspended execution may converge while Ready is False. Unknown probes and
missing/stale status must never appear healthy. Legacy `state` is a truthful
observed projection. `revision` remains the command CAS epoch, not a status version
or an alias of generation. Migration initializes generation from a legacy
revision once; later status publication and resync cannot consume a revision.

## Identity and names

Every new sandbox requires a caller-provided name, unique among live sandboxes
on that host (including reservations and sandboxes still being deleted). The
name is immutable; it becomes reusable only after deletion finishes. UUIDs
remain the durable identity and are never reused. The host generates the UUID
when none is supplied; an explicit UUID retains its reservation/retry semantics.
A name alone never authorizes adoption of an existing sandbox.

Reserve/Create without a name is invalid for a new identity, even when an
explicit UUID is supplied. An ID-only replay of an existing reservation may omit
its name and other creation fields: it uses the frozen reservation, without
renaming it. Existing unnamed records remain accessible by UUID; they are not
silently renamed or recreated. Compute clients pass the user-provided computer
name when reserving a new sandbox, not the provider name or an invented alias.

## Commands and operations

Reserve commits a reserved target. Create requests running. Pause, Start and
Suspend commit their requested target and an immutable operation intent before
any runtime/storage side effect. Delete commits a deleted target and retained
identity tombstone before teardown. Commands can return while reconciliation is
pending; lifecycle responses include the operation, and callers inspect Sandbox
and GetOperation. `Operation.outcome` explicitly distinguishes `accepted`,
`converged`, `failed` and `superseded`, with the accepted generation. The legacy
operation state projects these to pending/completed/failed; superseded is failed
with `aborted`. A successful transport response is not evidence of convergence.
A response lost to a client does not cancel accepted intent. Request-ID replay compares the original action,
target and expected revision, before checking current preconditions. A different
intent under an existing request ID is aborted. CAS compares the command revision,
not desired generation or status changes. A new command explicitly fails an older
pending operation with `aborted`, naming the superseding operation and generation. A completed or
failed operation is immutable. Temporary convergence failures remain pending and
are retried; they do not silently restore an earlier target. Suspension mode is
part of the target: converting a sealed memory suspension to filesystem-only
creates a new immutable filesystem generation without booting a runtime. It does
not mutate a named memory snapshot or falsely report the old memory generation
as the new mode. A filesystem-only suspension cannot manufacture saved RAM.

A failed lifecycle RPC is not replaced by historical GetOperation success: that
operation does not expose the original frozen CAS intent, and a lost response
might have been a conflicting-intent refusal. Clients retain the request ID and
report the outcome as uncertain; they may replay the identical frozen RPC or
inspect historical operations explicitly, but lookup alone cannot prove that a
different submission was accepted. This rule also applies to generic compute
wrappers around the provider.

## Scheduling and observation

One deduplicating work queue admits at most one reconciliation per sandbox at a
time. A fixed worker bound limits concurrent runtime/storage work across
sandboxes. Commands enqueue keys, not imperative tasks. Each pass reloads durable
desired state; periodic resync discovers missed enqueue notifications and runtime
exits. Failures use bounded exponential retry with jitter. Startup, exact-runtime
exit and guest proxy failure notifications enqueue the affected identity; periodic
resync is required even when notifications are lost. Status refresh does not
increment the revision and must not cause optimistic-concurrency refresh storms.
A global catalog authority section covers only synchronous record decisions and publications: runtime probes,
guest calls, launches, stops and filesystem operations never retain it. Publications
merge newer intent and cannot settle or overwrite a superseding generation.

The runtime observation seam identifies an exact incarnation and reports
running, paused, authoritatively absent, unknown, or identity-mismatched. Guest unreachability alone is not
proof of exit. Unknown/probe errors are surfaced and retried without replacing
an otherwise possibly live incarnation. Genuine guest busy/unavailable is distinct
from transport failure or missing runtime. Work and observations are bound to
sandbox identity, desired generation, accepted command revision and incarnation;
an exit from incarnation A cannot change incarnation B. Each pass re-reads intent before side effects and
completion, so the latest durable spec wins. Confirmed exit closes admission and
fences that incarnation before teardown, and replacement must prove the previous
writer is gone. Dead-runtime suspension bypasses guest Hold and seals the retained
files crash-consistently rather than treating unreachable Hold as live busy.
The controller preserves and reopens the current writable working set, then launches a new incarnation from that
working set when execution is still desired. It must not silently roll back to
an earlier checkpoint. A lost working set is an explicit recovery failure, not
permission to recreate an empty sandbox.

Checkpoint progress is bound to the accepted command revision, the working-set
identity, and a durable write epoch. The epoch advances before lifecycle reopening
of a writer: launch/restore, resume, or release of a host-owned guest Hold. A live
snapshot's temporary freeze/thaw stays in the same epoch because its capture is
never a resumable suspension plan. A failed capture may reuse its planned payload only while all
three bindings still match. Before reopening a writer, the controller durably
retires an unselected capture plan (and its exact owned payload); it never leaves
that payload eligible for a later suspension. Cleanup retries treat verified
absence as success, not permission or identity failures. Snapshot recovery fencing
immediately clears Ready, even if an earlier healthy observation is current.

## Replacement and deletion

Daemon startup uses replacement, not live adoption. Before serving, it closes
admission, tears down each recorded/planned runtime incarnation, and preserves
its writable working set. The durable desired target survives startup and
reconciliation re-establishes Running with a fresh incarnation. The service uses
the existing intentional-kill startup model and `KillMode=mixed`; it does not
claim live adoption. A reservation accepted for initial creation but not yet
launched retains its initial provisioning provenance across restart. A durable
`launch_source` is independent of observed/error phase and earlier runtime
lifetimes: image provisioning, one exact sealed checkpoint, or current writable
files with no fallback. Checkpoint provenance survives clone/reopen/rootfs/network
preparation and retry. It is consumed to current-file-only provenance in the same
FULL commit that advances the write epoch, immediately before admitting a runtime
writer attempt. Neither diagnostic Unknown nor failed startup cleanup erases it.
The selected source is pinned until that admission; a possibly used current writer
never gains image or historical-checkpoint fallback during migration. Replacing a
missing or damaged disposable prepared clone first retires its exact known handle,
then durably clears that handle and reserves a fresh working ID before cloning.
A crash after clone publication can therefore discover the new reserved object;
it never pairs an old UUID with a replacement created under the same ID.

Sealed generation publication, sandbox checkpoint selection, source provenance and
pins commit atomically. Writer admission and sealed publication stage their
record changes privately: a failed transaction leaves the caller's prior record
unchanged, so a later successful diagnostic save cannot publish a rolled-back
selection, consumed source or advanced epoch. Recovery of an older split-publication record may select
only its exact catalogued generation after authoritative writer absence and
matching capture revision, write epoch, working identity and payload identity; a
missing saved-memory generation remains explicitly incomplete, not fabricated.
A desired Paused sandbox whose runtime is absent is
unsatisfied: it must not boot and pause a replacement while pretending lost RAM
survived. A desired suspended sandbox seals the retained working set if suspension
was interrupted. Confirmed teardown, planned incarnation, checkpoint progress and
working-set identities remain durable across another crash, including failures
after fencing, teardown, sealing and launch. A stale checkpoint is never substituted
for the current working files. Runtime-owned loops, including balloon control,
stop when that exact incarnation is proven dead.

Deletion is a durable desired target. Startup and resync continue interrupted
teardown without requiring another Delete RPC. All owned runtime and working-set
identities are retained until teardown succeeds; only then is observed state
`deleted` and the operation completed. Deleted identities are never reused.
Named snapshots remain independently pinned and are not destroyed by source
sandbox deletion.

This controller does not add distributed leadership, live runtime adoption,
autoscaling or application-level readiness guarantees beyond the configured guest
and optional Docker-engine readiness check. A host has one daemon;
service startup and the existing catalog protections exclude another owner.
