# Session scratchpad

A persisted local session has a private working-storage directory outside the
checkout. It holds intermediate results, helper scripts and notes, not project
instructions or cross-session memory. Ordinary filesystem tools access it; there
is no scratchpad CRUD tool and it does not change the working directory.

## Identity and storage

The local session-store backend owns allocation. Roots live in one scratch
directory, `~/.bruh/scratch/` unless `scratchpad.dir` names another
([configuration](configuration.md)), keyed by the SHA-256 of
the canonical absolute journal path. The content root is `<hash>/`, ownership
metadata is the sibling `<hash>.owner`, and `.lock` serializes allocation. Metadata
is outside the model's working directory. Backend-owned metadata associates a root
with the journal's filesystem identity; a replacement journal must not silently
adopt the previous journal's files. The persisted identity is the journal's inode
and birth time. The device number is not: btrfs subvolumes, NFS and overlay mounts
get theirs at mount time, so it changes across reboots while the journal stays the
same file. Only where the filesystem reports no birth time is the device number
compared as well, failing closed. A live writer still pins the full identity,
device included. Both supported local storage backends and
unlisted child journals use the same allocation rules. Custom journals do not
put scratch files beside the journal, which may be inside a repository.

Allocation is lazy, after the journal exists and before the session's first model
request that can use tools. Opening and quitting an empty deferred session creates
neither its journal nor its scratchpad. Resume, compaction, model switches and cwd
changes reuse the same root. Manual journal moves/copies do not migrate scratch.
`--no-session`, unsupported storage backends/platforms and remotely pinned agents report
scratch unavailable rather than inventing a persistent unowned directory.
Allocation errors are visible; a path that could not be safely allocated is never
advertised as usable.

The initial allocator supports Unix, using anchored no-follow filesystem
operations; other platforms leave scratch unavailable. The scratch directory's
parent is trusted and resolved once; the directory itself must not be a symlink.
A configured directory whose parent is missing or not writable (a data disk
that is not mounted) makes allocation fail visibly rather than fall back to
`~/.bruh/scratch/`. Changing `scratchpad.dir` takes effect at the next start and
moves no files: a session whose root was left behind gets a fresh one in the new
directory unless its root and `.owner` file are moved along. Managed directories are
private (0700), and managed metadata and spilled outputs are owner-only (0600). Allocation rejects symlinks and mismatched ownership
metadata. A hash is a namespace, not authorization. Same-user agents are not
filesystem-isolated, and model-created file permissions follow the tools used.
A writer revalidates the journal, owner and advertised pathname each time. It
need not repeat directory syncs for entries it already successfully synced and
can still identify as unchanged. Creating an owner still syncs the owner before
publishing its contents directory; this does not sync arbitrary files written
by tools.

## Discovery and execution ownership

The model's system context identifies the absolute local/controller scratch path,
its lifetime and the unchanged working directory. This is recomposed context,
not a conversation message that compaction can remove. Scratch contents are never
automatically read, promoted to system instructions, or substituted for a
compaction checkpoint. Persistence of files is not persistence of model context.

Existing script `self.inspect({})` exposes the current optional `scratchpad` path.
Local child processes and the script guest environment receive `BRUH_SCRATCH`.
Unavailable scratch removes any inherited value. Explicit child-process environment
replacement (including `env: {}`) retains its existing semantics. There is no
process-global environment mutation and no override of `TMPDIR` or `os.tmpdir()`.

Every invocation captures its scratch path together with its journal identity.
Foreground, nested, background and blocking execution retain that captured
identity; switching the frontend to another session cannot redirect ongoing work.
A remote-pinned agent receives no controller scratch path or `BRUH_SCRATCH`.
An explicit remote call from a local agent must not export the controller's path
to that target. Remote scratch requires a separate target-qualified contract and
is not implemented by falling back to local execution.

## Children and forks

Each persisted child session owns a separate root; reusing an agent's display name
does not reuse an old incarnation's files. Collaboration shares explicit absolute
paths, not implicit shared writable ownership.

A fork gets a fresh writable root. It does not copy files, create hardlinks or
rewrite paths in copied history. Inherited absolute paths still refer to the
source's shared mutable files, not cutoff-time snapshots. The model's scratch
instructions make this distinction explicit. Snapshot-isolated artifacts are a
separate feature.

## Lifetime and output

Stop, runtime shutdown, actor deletion, session switching and crashes do not
remove scratch. Initial retention is indefinite: there is no age-only garbage
collection. Users can remove an inactive session's root manually, but doing so
also breaks any references from forks or other sessions. Stop all users/writers
first and preserve wanted deliverables elsewhere. Reusing a journal pathname for
a different journal also requires explicitly removing its old `.owner` metadata
after preserving/removing the old content; it is never reassociated automatically.
Sensitive working files remain
on disk until explicitly removed. Quotas, managed pruning and migration are later
features, not implied guarantees.

Model-facing local Bash and script overflow can reuse scratch's `outputs/`
subdirectory, preserving bounded previews and explicit failure notices. When no
scratch exists, their existing temporary spill behavior remains. Uploads,
screenshots, private diagnostics, browser profiles and transaction staging retain
their own storage and cleanup rules; they are not moved merely because they are
files. Remote output recovery is a separate concern.

## Verification

Offline fixtures cover lazy allocation; stable resume and cwd/compaction behavior;
separate sessions, children and forks; both storage backends; custom journal paths;
replacement and symlink refusal; owner-only modes; retention after writer/runtime
drop; prompt and introspection discovery; invocation-scoped shell/script env,
explicit empty env and removal of inherited values; and remote unavailability.
No network or authenticated provider is required.
