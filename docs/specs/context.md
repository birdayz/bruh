# Working directory and context files

The session has one working directory, and the model is told what it is.
Its separate [session scratchpad](scratchpad.md) holds persistent working files
outside the checkout without changing that directory.
Project instructions are part of the system prompt, not conversation history.
They are read at startup, before the first provider request, and again when
`:cd` moves the session.

Status markers: **implemented** — the code does this and there is a test.

## Discovery

**implemented.** Starting at the session working directory, walk through every
ancestor to the filesystem root. Load one context file from each directory,
ordered from the broadest directory to the working directory:

1. `AGENTS.override.md`
2. `AGENTS.md`
3. `CLAUDE.md`

The first file present in a directory wins there. An override replaces only the
file in its own directory; it does not suppress instructions from ancestors.
This gives more specific instructions the last word without hiding repository
or organization-wide rules.

**implemented.** Before project files, load `~/.bruh/AGENTS.md` when `$HOME` is
available. If that file is also found by the ancestor walk, include it only
once.

`--no-context-files` disables both global and project discovery.

## Prompt shape

**implemented.** The default bruh system prompt comes first, then how to use the
tools, then the working directory line and session scratchpad availability, then every loaded file with its path as a Markdown heading and its
contents unchanged. Paths make conflicting instructions attributable and keep
adjacent files from running together.

How to use the tools depends on which tools a request offers directly, so it is
chosen per request: `DIRECT_TOOLS_PROMPT` (bash for search, `edit` over one-off
replacement programs, several calls in one response, background rules) when
tools are direct, and `SCRIPT_TOOLS_PROMPT` when `script` is the only direct
tool (do as much as possible per script because every call re-sends the
conversation; the batchable shapes; return only what is needed; `bash`,
what `bash` resolves to, `edit` and the globals `SCRATCH`, `CWD`, `sleep`, `fs`,
`path`). Both variants are composed whenever the prompt is, so a tool mode
changed by a configuration reload applies at the next model step and each
variant's bytes stay identical between steps.

A missing file is normal. A discovered file that cannot be read as UTF-8 is a
startup error rather than silently running without instructions the user
expected to apply.

## Lifetime

**implemented.** Discovery is based on the session's working directory. Reading
a file in a nested directory does not discover another context file, and editing
a loaded context file does not mutate an already-running session. `:cd` (even to
the same directory) or a restart reloads context files.

## Old tool results

**implemented.** `tools.results.stub` shortens the request, never the
history: a tool result that is old and large is sent as one line naming a file
that holds its full text. The journal, `--resume`, compaction and every
frontend keep the result whole; only the copy assembled for the provider
changes (`bruh_core::stub`, applied at the model dispatch boundary before
result metadata is projected, so a stub keeps its result's metadata header).

```yaml
tools:
  results:
    stub: {after_steps: 10, min_bytes: 4096, batch_tokens: 20000}   # the default; also `on`
    # stub: off
```

- A result is **old** once `after_steps` later model responses have seen it,
  and **large** at `min_bytes` bytes or more. Results that carry images are
  never stubbed: a file cannot hold what the model was shown.
- Stubs are applied **in batches**. The old, large results not yet stubbed are
  stubbed together, and only once their size, estimated at 4 bytes a token,
  reaches `batch_tokens`. A stub changes the prompt from its position on, so
  it costs the provider's cached prefix behind it; one batch costs it once and
  saves at least `batch_tokens` on every later request. Stubbing every old
  result as it ages would rewrite the cache on every step.
- A stubbed result **stays stubbed**. Which results are stubs is a function of
  the history and the policy alone: core replays the requests the history was
  sent in (one before each model response it holds, and the next) and applies
  the batch rule at each. The same history therefore yields byte-identical
  requests on every step between batches and after a resume, and needs no
  journal state of its own. A changed policy or a compaction re-derives the
  stubs once, as either already changes the prompt.
- The stub is one line, enough to decide whether to read the file again:

  ```text
  [older tool result omitted to save context: 23514 bytes, 611 lines, first line: "diff --git a/src/lib.rs b/src/lib.rs"; full text in <scratchpad>/outputs/bruh-result-call_8Kx2-6f1c0e0d9a3b2c41.txt]
  ```

  The first non-blank line is quoted, control characters replaced, at most
  120 characters. The file lives in the session scratchpad's private
  `outputs/` directory (the system temporary directory without a scratchpad),
  is named by the call id and a hash of the text, is written once, owner-only,
  and holds the result exactly as history does. A result whose file cannot be
  written, or a scratchpad that is not owner-only, leaves the result whole.
- Each main request's usage record says what it stubbed: `stubbed_results`
  and `stubbed_bytes` ([token accounting](token-accounting.md)).
- Auxiliary requests (compaction summaries, naming) see results whole.

## Working directory

**implemented.** The session's working directory is where bruh started, until
`:cd` moves it. Built-in tools resolve relative paths against it, and every
`bash` call on the local computer starts there; a `cd` inside a command lasts
only for that command. Nothing a command does moves the session. Bruh runs the
independent calls of one response at the same time, so a `cd` that outlived its
command would decide another call's directory by which finished first, and a
directory changed as a side effect is state no transcript shows.

The system prompt says so, after the default prompt:

```text
Working directory: /home/me/project. Every `bash` call on this computer starts
here, so commands need no `cd` to it; a `cd` inside a command lasts only for that
command.
```

Without it, the only hint was a context file's path heading, and models copied
that path into a `cd` in front of their commands: across bruh's recorded
sessions, 54% of all bash calls began by changing into the directory they were
already in — 56% for GPT models and 54% for Claude in sessions whose directory has a
context file, against 25% and 3% where it has none. OpenAI's Codex CLI, which states
the directory, shows no such prefix in 2,303 recorded commands. A remote
computer's directory is its own; `await compute.list({})` inside `script` reports it.

## Changing directory

**implemented.** `:cd DIR` moves the session; `:cd -` returns to the directory
before the last move; `:cd` alone goes home, as in Vim and shells; `:pwd` shows
where the session is. The frontend expands `~` and `~/…`. A relative `DIR` is resolved against the session's directory when
the move happens, so `:cd a` then `:cd b` reaches `a/b`, and `.` and `..` are
resolved by name as a shell's `cd` does, not through symlinks. A move is a queued
action like `:compact`: it applies while idle, in order with queued messages. A
path that is not a directory, or a context file in the new tree that cannot be
read, refuses the move and changes nothing.

A move takes effect for:

- every later tool call: `bash`, `read`, `write`, `edit`, and the local
  computer's other tools;
- the system prompt, rebuilt with the new working directory line and the context
  files discovered from the new directory (none when discovery is disabled). The
  next request's prompt cache is cold once, as after a model switch;
- the frontend: the TUI updates its status bar and the paths it shows relative
  to the session, and lists the context files now loaded.

It does not change skills discovered at startup, running MCP servers, the
session's catalog entry (it stays listed under the directory it started in), or
the bruh process's own directory. Calls already running or in the background keep
the directory they started in. The move is not recorded in the session: resuming
starts wherever bruh was started, and the system prompt says where that is.
Recording it, so resume can offer the recorded directory, is a later step.
