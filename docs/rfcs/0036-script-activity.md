# RFC 0036 — What a script did, at a glance

**Status:** built, except merges and direct calls (docs/TODO.md). Core
computes, journals and restores the activity, the web boundary carries it as
the `ScriptActivity` effect, the web draws every script as its activity card
(the per-call tabs are gone), and the terminal draws it as rows with the whole
trace in its Ctrl-O view.
Every call is recorded in the call log and the host serves
`ListExecutionCalls` from it. [Scripting § Presentation](../specs/scripting.md#presentation)
and [§ The call log](../specs/scripting.md#the-call-log) describe it as built;
§ As built below says where it differs from this text.

## Problem

In script mode every turn is one `script` call, and a script call shows how
the model typed, not what it did. Its heading says `TypeScript · 40 lines`;
under it come the source and up to eight nested call rows, each a command line
or a JSON argument summary. To learn that a script read four files, searched
for a symbol, edited two files and ran the tests, a reader has to read the
script.

Fourteen days of journals on the author's machine (1,635 journals, 31,682
scripts, 107,187 nested calls; classified with rough patterns, not the shell
parser, so read the numbers as approximate):

- 25% of scripts (8,070) only explore: `read`, `fs.read*`, or `bash` running
  `rg`, `sed -n`, `cat`, `ls`, `find`, `git log/show/diff`. 43% explore at
  least partly.
- About 15,000 nested calls are Node's file internals around one read
  (`fs.open`, `fs.fstat`, `fs.read`, `fs.close`, `fs.access`): four rows for
  one file.
- What a script *changed* is already typed: commits, pushes, merges, test
  runs, schedules, skill loads and messages are effects with their own cards
  (core-tools § Commits, § Test results; agents § Messages a script sent).
  They hang below the script card, apart from the calls that made them.

A direct `bash` call is better off: `bruh-shell` describes an exploring
command as `Read`, `List`, `Search` and `Count` actions and the terminal draws
them as `Explored` (core-tools § Shell commands). Nothing does that for the
calls inside a script, and the web draws it for neither.

Other harnesses settled on the same answer. Antigravity's CLI groups calls
into past-tense rows (`Explored 1 file (transcript.jsonl)`, `Messaged 1
subagent`, `Spawning 1 subagent`), each opening to its calls.

## Decision

### A script's calls become a short list of activities

Core classifies every nested call of a script into exactly one *activity
kind* and aggregates them into groups, one group per kind, in the order the
kind first appeared. The script's `CodeExecution` presentation carries the
groups as `activity`. Frontends draw one row per group and open it to its
calls in the order they ran:

```
✔ script                                              2.4s
  Explored   4 files, 2 searches
  Edited     2 files  +18 −3
✘ Ran        cargo build · exit 101
  Tested     cargo test · 412 passed
  Committed  a1b2c3d Keep the settings panel open
  Pushed     1 commit to origin/main
  Messaged   reviewer
  Called     zigbee.list_devices ×3
```

Grouping by kind rather than by time keeps a script with forty calls to a
handful of rows, and a script is one step of the model's: the order inside it
matters less than what it amounted to. The order is still there one click
away: a group lists its calls in order, and the source and full trace stay
where they are (the web's `script` tab, the terminal's Ctrl-O).

### Kinds

| kind | from | row |
|:-|:-|:-|
| `explore` | `read*`, file reads and listings through `fs`, `globSync`, a `bash`/`child_process` command `bruh-shell` describes as exploration | `Explored 4 files, 2 searches, 1 listing` |
| `edit` | `edit`, `write`, file writes through `fs`; the presentation's `files` | `Edited 2 files +18 −3` |
| `test` | a call whose result carries a test report | `Tested cargo test · 412 passed` |
| `commit`, `push`, `merge` | a call whose result carries commits, pushes or merges | `Committed a1b2c3d subject`, `Pushed 1 commit to origin/main` |
| `message`, `spawn` | `agents.send/ask`, `sessions.send/ask`; `agents.spawn` | `Messaged reviewer`, `Spawned 2 agents` |
| `skill`, `schedule` | skill loads, schedule changes | `Loaded skill review`, `Scheduled 1 reminder` |
| `browser` | `browser.*` | `Browsed 3 pages` |
| `command` | any other `bash`/`child_process` call | `Ran 3 commands` |
| `tool` | anything else, one group per tool name | `Called zigbee.list_devices ×3` |

A call is in one group. The effect kinds win over `command`: a `bash` that
committed is in `commit`, not also in `Ran`. A call whose result carries
several effects (`git commit && git push`) is listed in each of those groups.
Every call is classified as it settles, including those past the audit's
itemized prefix, so the counts are always whole (§ Every call, recorded).

Web search (a `web.search` tool, backed by the browser or a search engine) is
parked; when it exists it gets its own kind.

### File noise folds into one read

`fs.open`, `fs.fstat`, `fs.read`, `fs.close` on one path, in a run, are one
`Read` of it. `fs.access`, `fs.stat`, `fs.lstat`, `fs.realpath` and
`fs.exists*` are exploration and count as nothing on their own: a script that
only checked a file exists shows `Explored 1 file`.

### Nothing is summarized away

A summary is a way in, never a wall. Every count opens to what it counts
(`4 more files` lists them), and every row opens to the calls behind it, with
their arguments and results, even when it first shows something of its own (an
exploration's actions, an edit's diffs, a commit's card). Folded noise is
folded only in the summary: the `fs.open`/`fs.close` calls behind a read are
in its row's calls. Calls past the audit's itemized prefix are recorded too
(§ Every call, recorded): a row lists its itemized calls, then `Show N more
calls` pages the rest in from the call log as ordinary call rows. The
`script` tab keeps the source and every call in order, paged the same way.

### Failures stay visible

A group counts its failed calls and its row says so (`Ran 3 commands · 1
failed`) with the glyph of a failure; the first line of the failure is under
the row, as a failed call's is today. A failed call is never folded into a
success. A call cut off by the script's end is marked not finished.

### Core computes, frontends draw

The classification lives in core (`bruh_core::execution::activity`). It runs
as each nested call settles, over every call, itemized or not, and the result
is kept on the `CodeExecution` presentation, so it is journaled with it and
restored on resume rather than recomputed from a clipped audit. Core is where
`bruh-shell` (tree-sitter-bash) runs; the web cannot parse shell, and the
terminal and web must not disagree. Effect groups take their membership from
the call that produced the effect (core already knows which settled call
reported a commit, a test report or a message).

It classifies the call's full arguments and result as they settle, not the
audit's excerpts, so a long command is still read as what it is.

### On the wire: a typed effect

Activity travels the way every other thing a call did beyond its text does
([web § Protocol](../specs/web.md#protocol)): as a message of
`proto/bruh/web/v1/effects.proto` packed in a `google.protobuf.Any` in
`ToolResult.effects`. Core keeps it inside its `CodeExecution` presentation
(`activity`) and journals it there; `crates/web/src/effects.rs` moves it out
for the wire, the presentation JSON beside it no longer repeats it, and
reading a result back puts it where core keeps it. A client that does not
know the kind skips it and draws the script as before. The terminal's binary
gRPC carries the same message.

```proto
// What a script's calls amounted to: one group per kind, in the order each
// kind first appeared (docs/rfcs/0036-script-activity.md).
message ScriptActivity {
  repeated ActivityGroup groups = 1;
}

message ActivityGroup {
  enum Kind {
    KIND_UNSPECIFIED = 0;
    KIND_EXPLORE = 1;
    KIND_EDIT = 2;
    KIND_COMMAND = 3;
    KIND_TEST = 4;
    KIND_COMMIT = 5;
    KIND_PUSH = 6;
    KIND_MERGE = 7;
    KIND_MESSAGE = 8;
    KIND_SPAWN = 9;
    KIND_SKILL = 10;
    KIND_SCHEDULE = 11;
    KIND_BROWSER = 12;
    KIND_TOOL = 13;
  }
  Kind kind = 1;
  // How many calls it has and how many failed, every call counted.
  uint32 calls = 2;
  uint32 failed = 3;
  // Its calls among the itemized ones: indexes into the presentation's
  // `calls`. Fewer than `calls` when some fell past the itemized prefix;
  // the full call log has the rest (§ Every call, recorded).
  repeated uint32 itemized = 4;
  // For KIND_TOOL: the tool's name.
  string name = 5;
  // For KIND_EXPLORE: what it read, listed, searched and counted, bounded.
  repeated ExploreAction explore = 6;
  uint32 explore_omitted = 7;
  // For KIND_COMMAND: each command and how it ended, bounded.
  repeated ActivityCommand commands = 8;
  uint32 commands_omitted = 9;
  // For KIND_BROWSER: the pages it navigated to, bounded.
  repeated string pages = 10;
  uint32 pages_omitted = 11;
}

// One thing an exploring call did, as bruh-shell describes it.
message ExploreAction {
  message Read {
    string path = 1;
    optional string lines = 2;
  }
  message List {
    optional string path = 1;
    optional string pattern = 2;
  }
  message Search {
    string pattern = 1;
    repeated string paths = 2;
    optional string glob = 3;
  }
  message Count {
    string path = 1;
  }
  oneof action {
    Read read = 1;
    List list = 2;
    Search search = 3;
    Count count = 4;
  }
  // The itemized call it came from, when it was itemized.
  optional uint32 call = 5;
}

message ActivityCommand {
  string command = 1;
  // Its exit status, when it ended with one.
  optional int32 exit = 2;
  optional uint32 call = 3;
}
```

Effect groups carry no copy of their effects: the commits, pushes, merges,
test reports, messages, skill loads and schedule changes are already
effects of the same result, and the row opens to their cards.

### Every call, recorded

The audit itemizes a script's first 128 calls within 64 KiB and only counts
the rest. Over the same fourteen days, 87 scripts (0.3%) went past 128 calls,
but they made 115,585 of the 223,193 calls (52%): loops polling a browser or a
phone, sweeps over files, Node's file internals. The largest made 24,813. Half
of what scripts did is therefore `N more calls · counted, not recorded`, which
breaks § Nothing is summarized away.

So every call is recorded, in two tiers:

- **The journal keeps what it keeps now**: the itemized prefix (first paint,
  resume, provider-independent replay) and the activity, which is accumulated
  as calls settle and so counts every call.
- **A call log beside the journal keeps every call**: one append-only file
  per session (`<journal>.calls/`), a line per call as it settles: its
  execution (outer call ID), ordinal, name, arguments and result (each up to
  64 KiB, clipped with its full size), outcome, computer and duration. It is
  not provider history, is never sent to a model, and is not read on resume.
  Writing is buffered and flushed at agent boundaries like the audit; a crash
  loses at most the unflushed tail, which the activity's counts still cover.
- **Drill-down pages it.** The web asks for a range of one execution's calls,
  optionally of one activity group; the terminal's Ctrl-O pages the same
  file. Itemized calls come from the journal as now; the rest from the log.
  A group's itemized calls are its first ones (the prefix is the script's
  first calls), so a row pages from `offset = itemized.length`.

  ```proto
  // In BruhService (proto/bruh/web/v1/web.proto):
  rpc ListExecutionCalls(ListExecutionCallsRequest) returns (ListExecutionCallsResponse);

  message ListExecutionCallsRequest {
    string conversation_id = 1;
    string agent = 2;                     // the root when empty
    string call_id = 3;                   // the script's outer ToolCall.id
    optional ActivityGroup.Kind kind = 4; // one group's calls; all when absent
    optional string name = 5;             // with KIND_TOOL: the tool's name
    uint32 offset = 6;                    // within the selection
    uint32 limit = 7;                     // the host may return fewer
  }
  message ListExecutionCallsResponse {
    repeated ExecutionCall calls = 1;     // in the order they ran
    uint32 total = 2;                     // the selection's size
  }
  message ExecutionCall {
    string name = 1;
    string arguments = 2;
    string result = 3;
    bool is_error = 4;
    optional uint64 elapsed_ms = 5;
    optional string computer = 6;
    uint32 ordinal = 7;                   // among all the script's calls
  }
  ```
- **Bounds.** A journal's call log is capped (256 MiB); past the cap a call
  is recorded without its arguments and result (name, outcome, duration), and
  past twice the cap only counted, which the reader is told. It is removed with
  its session, copied with a fork's journal, and survives compaction, which
  never touches it.
- **Missing log** (journals from before this, a deleted file): the host
  answers `NOT_FOUND`, and the web says so where the calls would have
  appeared (`Could not load the remaining calls: …`), keeping the counts and
  the itemized calls.

### One vocabulary for direct calls too

A direct `bash` call is classified the same way, so the web finally shows
`Explored` for an exploring command, and a direct call's heading and a
script's row use the same verb.

### The web

A script with `activity` is one card: a heading (status, `script`, elapsed,
and a chevron that opens the source and full trace), then one row per group,
visible while the card is collapsed. A row is laid out like the heading: its
status under the heading's, the verb, the summary, and a chevron at the right
under the heading's. Everything under a row (its notes, what it opens to, the
list's footer) starts at the verb column. A row opens in place:

- `explore`: one line per action, verb shown once for a run (`Read`,
  `Search`, `List`), paths and ranges in code type;
- `edit`: the file diffs (today's `Edits` tab);
- `command`: each command, with its exit status when it failed (one command
  is its row's summary instead), and the first lines of a failure under the
  row, after the failing call's summary when the group has several calls;
- effect rows: the cards they have today (commit, merge, push line, test
  results, message, skill, schedule, agent), inside the row instead of below
  the card, and in view without a click: these rows start open, and the row
  closes them. Open, the summary says only what no single card does (`2
  commits on main`, `2 runs · 10 passed, 1 failed`), so a row does not repeat
  the card under it; closed, it is the one-line summary again (`9b2e41f Keep
  the panel open`). Two exceptions wait for their click: a spawn row, whose
  agent cards carry whole tasks, and more than four messages, skills or
  schedule changes. One push is its row's line, range included (`1 commit to
  origin/main 4f1c2ab..9b2e41f`); several are their push lines, in view;
- `browser`: the pages it navigated to;
- `tool`: the calls as today's call rows.

Bounded lists end with how many more there were (`3 more actions`, `4 more
commands`, `2 more pages`). A row that shows something of its own keeps its
calls one click further (`27 calls`); every row's call list ends, when the
group has calls past the itemized prefix, with `Show N more calls`, which
pages them from `ListExecutionCalls` (a loading state while it waits, the
host's error if it fails). The script's `N more calls` line under the rows
opens the `script` tab and pages every remaining call into its list.

A failure's line stays under its row while the row is open, until the calls
themselves are in view and say it.

The card is the one framed surface. What a row opens to is not framed again:
lists (actions, commands, pages, calls) are lines at the verb column, an
effect's card and an opened call are a tint without a border, and a call's
arguments and result are a label over the text.

The per-call tabs go: the rows replace them. The `script` tab stays.

While the script runs the rows grow, with present-tense verbs (`Exploring`,
`Running`) for a group with a call still running.

### The terminal

A settled script is its heading and one row per group, nothing of its source:

```
• 837ms script · 4 calls
    Edited    2 files +5 -1
  ✘ Ran       sh build.sh · exit 101
              error[E0425]: cannot find value `x` in this scope
  ✘ Tested    cargo test · 2 passed, 1 failed
              tests::one_is_one · assertion `left == right` failed
⎿ ✎ src/lib.rs +1 -1
  1 - pub fn one() -> u32 { 1 }
  1 + pub fn one() -> u32 { 2 }
```

- **Heading**: the status glyph (`•`, or `✘` for a script that failed), its
  duration and computer where every tool puts them, `script` and how many
  calls it made, every call counted.
- **Rows**: a status column (blank for success, `✘` when any of the group's
  calls failed, `⏹` when one was cut off by the script's end), the verb in a
  ten-column verb column, then the summary. A row of several calls with
  failures says `· N failed`.
- **Summaries** read as the web's do, in the `Explored` vocabulary of a
  direct command (core-tools § Shell commands): paths relative to the
  session, line ranges in the scheme's `@number` colour, patterns in its
  `@string` colour, commands coloured as bash without a `cd` into the
  session's directory. One exploring action is the row's summary (`Read
  src/a.rs:1-20`); several are counted (`4 files, 1 search, 1 listing`) and
  the first four listed under the summary column, the verb once for a run,
  neighbouring reads of a file merged into the fewest ranges (at most three,
  `+N ranges`), then `… N more actions`. One command is its summary (`sh
  build.sh · exit 101`); several are counted and four listed, failed ones
  first in line, each with its exit status. `Tested` names the runners and
  the totals and lists up to four failed tests with their message's telling
  line. `Committed` is the hash and subject of one commit, or `N commits on
  main` above four of them; `Pushed` says how many commits went where and,
  for one push, its range. `Messaged` names the receivers, `Spawned` the
  agents (from the spawning calls' arguments), `Loaded` the skills,
  `Scheduled` the change, `Browsed` the pages and their hosts, `Called` the
  tool and `×N`.
- **Failures** stay in view: under a failed row, the line of the first
  failed call's output that names an error or a failure (else a panic, else
  its first line), prefixed with which call it was when the group has
  several, unless the row already listed what failed.
- **Below the rows**: changed files as diffs, as always; the logs and the
  returned value as a row each, whole when they fit on it (`⎿ Returned {
  "ok": true }`), else how many lines they have; the error that ended the
  script whole, bounded as before.

Ctrl-O (`:scripts`) opens the latest script's whole trace on the alternate
screen; ←/→ go to earlier and later scripts of the viewed transcript. It
holds the source and its text blocks, then every row opened to its itemized
calls (each with its arguments, pretty-printed, and its result or error
whole), then the calls past the itemized prefix, paged in from the call log
by `m` 200 at a time (`ListExecutionCalls` for a terminal on a host, embedded
or a daemon; the session store's call log for `BRUH_IN_PROCESS=1`), then the
diffs, logs, returned value and error. A page that cannot be loaded says why
where the calls would be. Ctrl-R keeps every tool's literal output.

Why a view and not the transcript expanded in place: scrollback is
append-only (markdown § append-only); a settled row is the terminal's, not
bruh's, once it has scrolled. Expanding in place would mean rewriting the
whole scrollback (as Ctrl-L does) on every toggle, losing the reader's place
in it, and a 200-call script's trace would bury the conversation. The
alternate screen pages any amount of detail and gives the transcript back
unchanged.

The running block keeps its live call rows: activity is computed for the
finished presentation (§ As built, *Not live*), and the terminal does not
classify. The settled exchange replaces the block.

## As built

Where core differs from, or settles what, the text above leaves open:

- **Classified at admission, folded at settle.** A call is classified when
  the host admits it (it has the full arguments there; the audit keeps
  excerpts) and counted into its group when it settles. Groups are ordered by
  their earliest call's place in the audit's order, not by when calls settled,
  and each list keeps the earliest calls by that order, so concurrent calls
  that settle out of order still read in call order.
- **`fs` from the request.** Writing a file through `fs` is traced as
  `fs.open` too (`writeFileSync`, an `open` for writing), so the host
  classifies `fs` calls from the request: a write admission, a handle
  mutation, or any operation on a handle opened for writing (its `close`
  included) is an `edit`; an `open` for reading is a `Read` of its path.
  `fs.access`, `fs.stat` and the like add no action of their own (so a
  script that only checked a file exists shows an `explore` group with a call
  and no actions, not `Explored 1 file`).
- **Each action once per group.** Not only consecutive `fs` reads of one
  path: any identical action (the same read, listing or search) in a group is
  listed once, so a loop reading one file reads as one file. Its calls are
  all still in `itemized`.
- **Paths under the command's `cd`.** An exploring command's relative paths
  are joined to its leading `cd` (as written); a listing or search without a
  path names that directory.
- **Commands as written**, including the `cd … &&` prefix core renders for a
  `child_process` call, clipped to 1 KiB. A `bash` that succeeded has exit 0;
  a streaming `child_process.spawn` settles when it starts and gets its exit
  status (and failure) when it exits.
- **Names.** `agents` with `action` `create`/`spawn` is a spawn, with
  `send`/`ask` a message; `skills.load` and `skills` with `action: load` are
  skill loads; `schedule.get`/`schedule.list` stay tools.
- **Merges** are not marked: commands do not report merges yet.
- **Not live.** The activity is computed for the finished presentation; while
  a script runs, frontends have only the live nested-call reports. A script
  interrupted before it finished is restored with an activity derived from
  its itemized calls.
- **Older journals.** A presentation without activity gets one derived from
  its itemized calls where presentations are bounded (made or restored).
  Which call made a commit, push or test run was not recorded then, so
  derived activity has no effect groups (those calls are commands), and the
  counted calls are one `tool` group without a name.
- **On the wire**, a group of a kind the reader does not know is skipped,
  and an explore action it does not know is counted in `explore_omitted`.
- **The call log's layout.** `<journal stem>.calls/` is a directory with one
  file per execution (`c-<call id>.ndjson`, or `h-<sha256>.ndjson` for an id
  that is not a plain file name), so a page reads one execution's file and a
  fork copies files. Both local backends share it (the SQLite catalog only
  indexes journals); it sits behind `SessionWriter::call_log` and
  `SessionStore::call_log` (append a batch, page one execution with an
  optional group). A record also carries the groups the call counted in, so a
  group's page is a scan. Itemized calls are logged too: the log alone pages
  every call in order.
- **Bounds on the wire.** A page also says how many of the execution's calls
  were only counted (`unrecorded`), and a call its full sizes when clipped
  (`arguments_bytes`, `result_bytes`) and whether it was kept `bare`.
- **Flushing** is at the audit's agent boundaries, when an execution ends,
  and when 8 MiB are pending. A streaming child is recorded when it exits; a
  call still running when its execution ended, as not settled. An execution
  starts its file afresh when it begins, so a script under a call id used
  before (a provider that repeats ids; a script run again after a restart)
  leaves no stale calls.
- **A reused call id** cannot page another script's calls: the request
  carries the script's call count (`expected_total`) and a log holding a
  different number under that id is refused (`FAILED_PRECONDITION`).
  Providers mint ids unique within the conversation (provider § Tool call
  ids), so this is the defence, not the rule.
- **The bound is per journal**, not per session: each agent's journal has its
  own log and its own 256 MiB.
- **Removal.** Nothing deletes sessions yet; `remove_calls` removes a log
  with its journal for whatever does. A fork copies the logs of the
  executions in its prefix (whole logs: forks cut by records, not by call);
  an agent's journal has its own log, found through the agents manifest.
- **The script with no calls** is its heading; the `script` tab has its
  source and returned value. A result without activity (an old journal's
  output parsed from text) draws the same heading with its effect cards
  below it.

## Alternatives

- **Classify in each frontend.** The web would need its own shell parser and
  would disagree with the terminal on the edges. Rejected.
- **Chronological runs** (agy's choice: `Messaged`, `Explored`, `Messaged`).
  Faithful to order but a long script becomes a long list again. Order stays
  available inside each row.
- **Activity as untyped presentation JSON.** The first prototype did this;
  it bypasses the typed effects every other extracted fact uses, needs a
  hand-written validator in each client, and gives the terminal's gRPC
  nothing typed. Rejected for the effect.
- **A bigger audit instead of a call log.** Raising the itemized prefix to
  thousands of calls puts megabytes per script into the journal, which is
  read on every resume and paged to every client. The journal keeps the
  first paint; the log keeps the rest.

## Not done

- Web search, as a tool and as a kind.
- Per-kind priorities for which rows to show when there are many kinds; there
  are at most a dozen.
- Classifying MCP calls by server semantics (a `zigbee.set_state` as a change
  rather than a call).
