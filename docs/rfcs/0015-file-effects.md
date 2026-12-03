# RFC 0015 — What a command changed

**Status:** draft. Written down, not started. Nothing here is built.

Builds on [Shell commands](../specs/core-tools.md#shell-commands), which
describes what a `bash` call *meant* to do by parsing it. This proposes
observing what it *did* to the filesystem, and drawing that.

---

## Why

Edits made through `bash` are invisible. `edit` and `write` are drawn as diffs;
a Python heredoc that rewrites three files is drawn as `❯ bash python3 - <<'PY'`
and three lines of whatever it printed. The person watching cannot see what
changed without reading the script, and often not even then: the replacement
is computed.

That is not a corner. Over bruh's recorded sessions (163 sessions, 56,646 bash
calls, counted with rough regular expressions):

| bash calls that write files | calls |
|---|---|
| Python writes (`open(p, 'w')`, `write_text`, `write_bytes`) | 8,436 |
| `cat`/`tee` heredocs | 2,459 |
| `rm`, `mv`, `cp` | 2,311 |
| `sed -i`, `perl -i` | 1,210 |
| **for comparison: `edit` and `write` tool calls** | **7,558** |

Models change files through the shell about as often as through the tools made
for it, even with `edit` and `write` on offer.

A parser cannot close this gap. `bruh-shell` reads intent from the command
line, which is exactly right for exploration — only the command says that `sed`
printed lines 120–350 or what `rg` looked for — and exactly wrong for a script,
a build, a formatter or a code generator, whose effects are not in the command
at all. The two answers are complementary:

- **Parsing** knows ranges and patterns, and nothing about programs it cannot
  read.
- **Observation** knows every file touched, by any program, and nothing about
  why.

## What observation buys

1. **Diffs for shell edits.** A command that changed files is drawn with the
   changes, the same code block `edit` gets: `❯ bash python3 - <<'PY' · 2 files`
   above a diff of each. The largest single improvement available to the
   transcript.
2. **A verifier for the exploration view.** Today a command is drawn as
   `Read`/`Search` only when every program in it is known to be read-only,
   because a write drawn as a read hides what the agent did. With observed
   writes, any write disqualifies a command regardless of what the parser
   thought. The rule stops being a promise and becomes a check, and the parser
   can then accept more (`git diff`, `python3 -c` that only prints) without
   that risk.
3. **Later, not now:** a per-turn "files changed" summary, undo of a command
   from its before-images, and telling the model which files its command
   touched (a formatter it did not expect to run, say). Each is its own
   decision; none is in scope here.

## Decision

**Trap write-intent filesystem calls with a seccomp user-notification filter
installed on the command's process tree; snapshot each file before its first
modification; record the effects durably by content hash; derive diffs for
presentation the way `edit` diffs are derived.**

Linux first. Elsewhere, and wherever the filter cannot be installed, a command
has no recorded effects and is drawn as it is today.

### Mechanism

The bash child installs a filter in `pre_exec`, before `bash` itself runs, so
every descendant inherits it. The filter returns `SECCOMP_RET_USER_NOTIF` for
calls that can change a file and `SECCOMP_RET_ALLOW` for everything else:

- `open`, `openat`, `creat` — only when the flags argument has `O_WRONLY`,
  `O_RDWR`, `O_CREAT` or `O_TRUNC`. BPF can test an integer argument, so plain
  reads never leave the kernel. This is what keeps `cargo build`, which opens
  thousands of files to read them, at full speed.
- `openat2` — always: its flags are inside a `struct open_how` that BPF cannot
  dereference.
- `truncate`, `rename`, `renameat`, `renameat2`, `unlink`, `unlinkat`,
  `rmdir`, `mkdir`, `mkdirat`, `link`, `linkat`, `symlink`, `symlinkat` —
  always.
- `io_uring_setup` — refused with `ENOSYS`. io_uring can open and write without
  a system call per operation, which seccomp never sees; programs fall back to
  ordinary calls.

`write`, `pwrite`, `ftruncate`, `fallocate`, `copy_file_range` and shared
`mmap` need no trap: each acts on a descriptor that had to be opened for
writing, and that open was trapped.

A supervisor thread in bruh owns the listener descriptor. For each
notification it reads the path from the process's memory
(`process_vm_readv`), resolves it against the directory descriptor or the
process's working directory through `/proc/PID/fd` and `/proc/PID/cwd`,
confirms with `SECCOMP_IOCTL_NOTIF_ID_VALID` that the process did not die and
get its PID reused meanwhile, snapshots the file if it existed and has not been
snapshotted in this command, and answers `SECCOMP_USER_NOTIF_FLAG_CONTINUE`.
The kernel then performs the call itself, as if never interrupted.

This is observation, not enforcement. A path read from another process's
memory can change between the read and the call; that cannot be used to deny
anything safely, and is harmless for recording. Enforcement, if wanted, is
[Landlock](#rejected-alternatives)'s job.

### Effects

When the command ends, each trapped path is hashed again. A command's effects
are a list, in first-touch order:

```text
{ path, kind: created | modified | removed | renamed { from },
  before: sha256?, after: sha256?, bytes_before, bytes_after }
```

Before- and after-images go into a content-addressed store under `~/.bruh`,
outside the journal. The list itself — paths and hashes, a few hundred bytes —
is durable on the tool result, so the spec's rule still holds: presentation is
derived from the durable request and response, at finish and on resume, and
the journal holds no second copy of a file body. A missing blob (deleted
store, another machine) degrades that file to "modified, no diff", never to an
error.

What is snapshotted is bounded, because `cargo build` rewrites hundreds of
existing files under `target/` on every incremental build:

- Only files inside the session's directory, and not under the directories a
  repository ignores. Outside that, an effect is recorded without images.
- Only files up to a size cap (say 1 MiB), and only text. Larger or binary
  files are recorded as modified, with sizes.
- At most N files per command get images; past that, paths only.

### Presentation

`ToolPresentation::Command` gains the effects that have diffs. The TUI draws
the command heading as today, then per changed file the same numbered,
highlighted code block `edit` gets, bounded like `write`'s: a `sed -i` across
200 files says so in one line and shows the first few. A command with effects
is never drawn as exploration.

### Where it runs

- **Local bash** (`crates/core/src/tools/bash.rs`) spawns its own child and
  owns the `pre_exec` hook; the supervisor lives beside it.
- **Docker sandboxes** run commands through `sandboxd`, which would host the
  same supervisor and return effects and blobs over `compute-protocol` when
  the command ends. Whether Docker's default seccomp profile lets a container
  install a listener has to be checked before this part is promised.
- **SSH computers** have no agent to host a supervisor; no effects.

## Problems the prototype has to answer

1. **Processes that outlive the command.** When the listener descriptor
   closes, every call the filter would have trapped fails with `ENOSYS`. A dev
   server started with `background: true`, or a daemon a command forks off
   (`sccache`, a language server), keeps the filter for life, so its next
   write-open breaks the moment the supervisor goes away. The supervisor
   therefore has to live as long as any process in the tree — for a background
   task its lifetime; for something that detached, bruh's. After bruh exits
   those processes break. This is the largest open risk, and it may decide
   between this design and the alternatives.
2. **`no_new_privs`.** Installing a filter without `CAP_SYS_ADMIN` requires
   `PR_SET_NO_NEW_PRIVS`, which disables setuid and file capabilities for the
   whole tree: `sudo`, `su`, `ping`, `fusermount3` stop working inside a traced
   command. (Installing it in a user namespace instead does not help; setuid
   gains nothing there either.) bruh's own `sudo: true` path is separate and
   can stay untraced, but a command that calls `sudo` itself would fail where
   it works today. Options: detect such commands and run them untraced; or
   accept it.
3. **One listener per process.** The kernel refuses a second user-notification
   filter in one filter chain (`EBUSY`). A command that runs a tool doing the
   same thing — some container runtimes, other agents — would fail. Same
   options as above.
4. **Cost.** Each trapped call is a round trip to the supervisor; each first
   write to an existing file in scope is a copy. To be measured on clean and
   incremental `cargo build`, `go test ./...`, `npm install`, `bazel build`,
   and a heredoc edit of three files.
5. **Attribution of renames.** Editors and Python's `os.replace` write a
   temporary and rename it over the target. The effect is "modified target",
   with the target's before-image taken at the rename, not "created temp,
   removed temp, renamed".
6. **Store lifetime.** When blobs are reclaimed: with their session, by age,
   by size. `~/.bruh/sessions` is 457 MB here already; images must not double
   that.

## Phasing

1. **This RFC.**
2. **Spike, outside bruh:** a small binary, `fx -- bash -lc CMD`, printing the
   effects as JSON. Answers problems 1–5 with numbers before any of bruh
   changes.
3. **Local bash behind a config flag**, effects durable, diffs drawn.
4. **The exploration verifier:** observed writes disqualify the
   `Read`/`Search` view, and the parser is allowed to accept more.
5. **`sandboxd`.**

## Rejected alternatives

- **ptrace (strace).** Stops the process on every traced call, including
  reads unless filtered, costs builds several-fold, and a process can have only
  one tracer — a model running `gdb` or `strace` inside a traced command would
  fail.
- **`LD_PRELOAD` shims.** Blind to statically linked programs and to anything
  making system calls directly; the Go toolchain is both.
- **inotify.** Reports after the fact, so there is no before-image; cannot
  attribute a change to the command rather than to the editor the user saved
  from at the same moment.
- **fanotify.** Watching a whole tree needs `CAP_SYS_ADMIN`; unprivileged
  fanotify can only mark individual inodes. It also sees every process,
  including the user's editor.
- **eBPF or the audit subsystem.** Root.
- **`git status` before and after.** No kernel features and works anywhere,
  which makes it the obvious fallback for macOS. But it sees only the working
  tree of one repository, misses ignored and out-of-tree files, costs a status
  walk of the repository per command, and attributes the user's concurrent
  edits to the agent.
- **bubblewrap with an overlay.** Complete — every write lands in the upper
  directory, io_uring and `mmap` included — and the only design that could
  show changes *before* they take effect. But nothing the command writes is
  visible outside until it is committed back: a dev server, a second tool, the
  user's editor all see the old tree, and committing deletions and renames from
  an upper directory is its own project. Worth its own RFC as an opt-in "review
  before apply" mode; wrong as the default.
- **Landlock.** Enforces, does not observe: it can deny writes outside the
  session's directory or reads of `~/.ssh` without privileges and without the
  races above, and newer kernels can audit its denials. Complementary policy,
  not a replacement. A natural neighbour for the same `pre_exec` hook later.

## This machine

Checked while writing, on a current Linux kernel: Landlock in the active LSM list,
unprivileged user namespaces enabled, `bwrap` installed, `strace` not.
Everything the decision needs is available without root.
