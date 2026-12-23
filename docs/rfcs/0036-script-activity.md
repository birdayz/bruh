# RFC 0036 — What a script did, at a glance

**Status:** proposed on branch `feat/script-activity`. The web side is
prototyped against demo data (`npm run demo`, `/c/activity`); core and the
terminal are not built yet.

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
where they are (the web's `script` tab, the terminal's Ctrl-R).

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
Calls past the audit's itemized prefix are not classified; the frontends say
`N more calls` from `omitted`, as they do now, so the summary never claims
less happened than did.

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
in its row's calls. Calls the audit counted but did not record (past its
itemized prefix) are said to be unrecorded, not shown as if hidden one click
away. The `script` tab keeps the source and every recorded call in order.

### Failures stay visible

A group counts its failed calls and its row says so (`Ran 3 commands · 1
failed`) with the glyph of a failure; the first line of the failure is under
the row, as a failed call's is today. A failed call is never folded into a
success. A call cut off by the script's end is marked not finished.

### Core computes, frontends draw

The classification lives in core (`bruh_core::execution::activity`) and runs
where the `CodeExecution` presentation is built, live and on resume. It is
derived from the audit (call names, arguments, results) and the presentation's
own files and effects, so it needs no new journal record, like a diff. Core is
where `bruh-shell` (tree-sitter-bash) runs; the web cannot parse shell, and
the terminal and web must not disagree.

The audit clips arguments within its 64 KiB budget. A command whose arguments
were clipped is a `command`, never guessed to be exploration; a read whose
path survived is still a read.

`activity` rides in the presentation JSON, beside `calls` and `files`, not in
`effects.proto`: it is a view of the call, rebuildable from it, not a fact the
call produced. The effects stay the record; an effect group points at them by
kind and the frontends render the cards they already have.

Shape (presentation JSON, snake case):

```json
"activity": [
  { "kind": "explore", "calls": [0, 1, 2, 4], "failed": 0,
    "explore": [
      { "kind": "read", "path": "src/a.rs", "lines": "120-350", "call": 0 },
      { "kind": "search", "pattern": "fn main", "paths": ["src"], "call": 1 },
      { "kind": "list", "path": "docs", "call": 2 } ] },
  { "kind": "edit", "calls": [3], "failed": 0 },
  { "kind": "command", "calls": [5], "failed": 1,
    "commands": [{ "command": "cargo build", "exit": 101, "call": 5 }] },
  { "kind": "tool", "name": "zigbee.list_devices", "calls": [6, 7, 8], "failed": 0 }
]
```

`calls` index the presentation's `calls`. `explore` items are `bruh-shell`'s
`Action`s with the call they came from; neighbouring reads of one file merge
their ranges, as the terminal's `Explored` does. `browser` groups carry the
pages navigated to (`pages: [{ url }]`).

### One vocabulary for direct calls too

A direct `bash` call is classified the same way, so the web finally shows
`Explored` for an exploring command, and a direct call's heading and a
script's row use the same verb.

### The web

A script with `activity` is one card: a heading (status, `script`, elapsed,
and a chevron that opens the source and full trace), then one row per group,
visible while the card is collapsed. A row opens in place:

- `explore`: one line per action, verb shown once for a run (`Read`,
  `Search`, `List`), paths and ranges in code type;
- `edit`: the file diffs (today's `Edits` tab);
- `command`: each command, with its exit status and the first lines of a
  failure;
- effect rows: the cards they have today (commit, merge, push line, test
  results, message, skill, schedule, agent), moved inside the row instead of
  below the card;
- `tool`, `browser`: the calls as today's call rows.

The per-call tabs go: the rows replace them. The `script` tab stays.

While the script runs the rows grow, with present-tense verbs (`Exploring`,
`Running`) for a group with a call still running.

### The terminal

The settled script shows the rows in place of its eight call rows, glyph,
verb column, summary:

```
❯ 2.4s script
    Explored   4 files, 2 searches
    Edited     2 files  +18 −3
  ✘ Ran        cargo build · exit 101
               error[E0425]: cannot find value `x` in this scope
    Tested     cargo test · 412 passed
```

Diffs follow the rows as they do now. An `explore` row lists up to four of
its actions under it (the `Explored` style of direct commands), then `+N
more`. The running block keeps its live call rows; only the settled exchange
changes. Ctrl-R keeps the source and every call.

## Alternatives

- **Classify in each frontend.** The web would need its own shell parser and
  would disagree with the terminal on the edges. Rejected.
- **Chronological runs** (agy's choice: `Messaged`, `Explored`, `Messaged`).
  Faithful to order but a long script becomes a long list again. Order stays
  available inside each row.
- **A typed `Activity` effect in `effects.proto`.** Effects are facts the call
  produced and are journaled; activity is a view rebuilt from the call.
  Keeping it in the presentation means no journal or proto change.

## Not done

- Web search, as a tool and as a kind.
- Per-kind priorities for which rows to show when there are many kinds; there
  are at most a dozen.
- Classifying MCP calls by server semantics (a `zigbee.set_state` as a change
  rather than a call).
