# Terminal panels

Ctrl-P (provider/model/effort), Ctrl-S (sessions), Ctrl-K (available and loaded skills), Ctrl-M (MCP management), Ctrl-H (computers), Ctrl-W (diagnostics), Ctrl-R (tool outputs), Ctrl-O (script detail), Ctrl-G (live sessions), Ctrl-B (background tasks), and Ctrl-N (the live browser view, see [browser](browser.md#in-the-terminal))
share one frontend-owned visual language. Their colon-command equivalents use
the same views. None of this presentation belongs in core.

- Bold cyan-blue headlines, a muted subtitle/breadcrumb, and a fine divider.
  The terminal's cyan is the accent, matching the existing MCP headline.
- Selection has both a `❯` marker and a restrained blue background; colour alone
  must not be needed to find it. Secondary metadata is quieter than names.
- Key hints stay at the bottom, with accented keys and muted descriptions.
  Lists scroll independently of their headline, column headings, and hints.
- Insets and optional metadata give way on small terminals. Even a one-cell
  viewport must be safe. Returning restores the unchanged chat draft and reuses
  the existing alternate-screen resize/rebase protocol.

## Navigation

The panels support both arrow keys and Vim-style keys: Up/k and Down/j
move, Right/l and Enter select, Left/h and Escape go back (closing at the root).
`q` closes the whole panel from any navigation level, without changing the chat
draft. The panel's Ctrl shortcut also closes it. These aliases do not apply to
text-entry fields such as an OAuth callback: there, letters remain literal input.

## Help

`:help` opens a read-only, scrollable command catalog generated from the same
names used by colon-command completion: frontend commands and registered plugin
commands, deduplicated. There is no separate help command list or hand-maintained
documentation. Registrations currently expose names, not usage or descriptions,
so the panel lists names only. It uses the same panel shell, supports arrows/j/k,
PgUp/PgDn and Home/End, and closes with Escape/q/Ctrl-C. It is available during
model and tool activity; opening it does not send a model request or add anything
to the conversation. Resizing and closing preserve the chat draft and caret.

## Sessions

The session catalog is a table, newest activity first as supplied by the store.
The primary column shows the manual name or journal filename, and marks the
current conversation. Wider terminals add relative activity, project, and model
columns; narrow terminals retain the session column rather than squeezing every
column into unreadable fragments. Text is ellipsized on grapheme/display-column
boundaries. A selected-session preview shows its journal path and provider/model
without changing the catalog or loading the conversation.

In an in-process terminal (`BRUH_IN_PROCESS=1`; default `bruh` on an embedded
host words it as an attached terminal does), selecting a session that another
bruh process holds open leaves the current conversation in place and says so on
the command line
("can't resume …: it is open in another bruh process"). One held by another live
root in this process is focused instead.

An [attached terminal](daemon.md#the-attached-terminal) joins a session already
hosted by the same daemon, preserving its agents, queued input and running work.
Only this terminal's selection changes; the previous session continues unchanged.
Selecting the current session is a no-op. A session held by a separate process
or another server is still refused without leaving the current session.

The catalog's page number and selected position are visible. Existing arrow/j/k,
PgUp/PgDn, refresh, and Enter bindings retain their meanings. Ctrl-S closes its
own panel, as Ctrl-M does; Ctrl-P also closes its own panel. Escape still goes
back a level where appropriate. Empty catalogs stay in the panel with a useful
empty state and the refresh/close hints.

`/` searches the catalog by name only; unnamed sessions never match a
nonempty query, and paths, projects, models and transcripts are not searched.
Search loads every catalog page's metadata once, then filters in memory as the
query is typed. Because only names are searchable, search lists only named
sessions, including before the first character. The query is its own accented
row above the table (`/ query▏`), not the muted subtitle: pressing `/` must
visibly change the panel. Matching is fuzzy: the query's characters must appear in order,
case-insensitively, but not necessarily adjacent. Better matches (consecutive
characters, word starts, fewer gaps) rank first; equal scores keep catalog
order. Matched characters are underlined. While searching, the query is a
text-entry field: letters (including j/k/h/l/q) are literal, Backspace edits,
Up/Down and PgUp/PgDn move among the matches, Enter resumes the selected match,
Escape clears the search and returns to the paged catalog, and Ctrl-S closes.

Automatic names update the owning session's cached status-bar label and window
title without appending conversation rows or creating a turn. Path, generation
and increasing metadata revisions guard delayed updates, including nonselected
live sessions. A pending manual rename or clear keeps its optimistic label;
confirmed manual revisions reject older automatic events. Escape also cancels
idle naming maintenance, without changing the draft or stopping another root.

## Live sessions and forks

These live-root hosting rules apply to in-process terminals, and to the forks
default `bruh` hosts beside its [embedded host](daemon.md#the-embedded-host)'s
root. Attached terminals use the client-local session selection described
[above](#sessions).

`:fork` (Ctrl-F, preserving a draft) captures the selected root's committed publication even while that root
is generating or running tools. The frontend builds a new root through its
application factory, with fresh task, agent and resource owners, then opens its
empty composer. It does not submit the source's last question again. The source
continues unchanged; its draft, queued input and unfinished output stay with it.
Only one fork construction runs at a time, with visible pending/failure feedback;
the terminal host admits at most sixteen live roots.

`:live` (Ctrl-G, preserving a draft) opens the live-session selector. Selecting a row changes only the view
and input target, preserving every session's composer and display state. The
existing Ctrl-S / `:sessions` catalog remains saved-session resume, not the live
selector. Choosing a journal owned by another hosted root focuses that live view
instead of replaying its active writer. Choosing the currently selected journal
retains ordinary same-session resume, including metadata refresh. All runners
continue behind either panel. Escape stops only the
selected root's current turn; quitting closes every hosted root and its owned
resources, including a pending construction job, before giving back the terminal.
Hosted shutdown runs concurrently, with bounded driver and resource-close graces
and a ten-second overall host deadline; emergency Drop revokes remaining owners.

## Script detail

Ctrl-O or `:scripts` opens the latest finished script of the viewed
transcript whole, as Claude Code's Ctrl-O opens a transcript's detail; the
transcript draws a script only as its activity rows
([scripting § Presentation](scripting.md#presentation)). The subtitle numbers
it among the transcript's scripts and gives its status, duration and call
count; ←/→ (h/l) go to earlier and later scripts, each from its top, and
↑/↓, j/k, PgUp/PgDn, Space, Home/End and g/G scroll. Its rows: the source
(numbered, highlighted) and each text block, then `What it did`: every
activity row followed by its itemized calls, each with its arguments
(pretty-printed JSON) and its result or error whole; then the calls past the
itemized prefix, which `m` pages in from the call log 200 at a time,
numbered among all the script's calls (a loading line while it waits, the
reason when a page cannot be loaded); then the diffs, logs, returned value and
error. A background task's script result is listed too, without paging (its
calls are logged under the call that started it). Esc, q and Ctrl-O close it;
the draft is untouched and the transcript comes back unchanged.

Ctrl-O moved here from `:live` (now Ctrl-G) because it is the key people know
for transcript detail. Ctrl-G is free in the composer; inside the browser view,
which has its own keys, it still hands the browser back.

## Background tasks

Ctrl-B or `:tasks` opens the root's background tasks, newest first: the table
the status bar's `N bg` and `N ready` count. Each row has the task's number
(the one its transcript line names), its state, how long it has run, its tool,
and what it was started with on one line: a bash command as typed, a script's
line count and first line, otherwise the arguments that say most. States are
queued, running, ready (finished, its result not yet collected), finished,
failed and cancelled, each with a glyph as well as a colour. An open task's
time counts on while the panel is open; an ended one's is final. Narrow
terminals drop the number and tool columns, then the time. When there is room,
the selected task's whole command, its whitespace run together, sits under the
table. The selection follows the task rather than the row as new ones start.
An empty table says so, and how tasks come to exist.

Enter (or Right/l) opens the selected task whole: its command or script source
as written, its other arguments (`background`, `timeout_ms`, …), and where its
result is: waiting for the model to collect it, collected, cancelled with none,
or not started for want of a slot. A finished task's result is in Ctrl-R under
`task N · tool`. Left/h or Escape goes back to the list; q and Ctrl-B close
the panel from either level.

The panel is read-only: collecting and cancelling stay with the model's tasks
tool. An attached terminal shows what `Watch` sends
([web](web.md#background-tasks)): the newest 100 tasks, long arguments cut
short, and the subtitle counts the older ones left out.

## Models and MCP

Provider/model/effort selection uses the same header, selected rows, scrolling,
and hint treatment, including the browser-login handoff. MCP lists align server,
state, and (when space permits) transport and tool count. State labels retain
their explicit text and semantic colours. MCP details distinguish metadata,
actions, diagnostics, and authorization links without making every row a heading.

## Verification

Pure ratatui-buffer tests assert layout and colour, including wide Unicode,
long lists, empty states, and tiny terminals. PTY tests exercise the actual
shortcuts, table headings, selection, resize, and return to the original draft.
No provider/network calls are needed for these tests.
