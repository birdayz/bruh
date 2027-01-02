# Session panel

**Implemented in the web client and the full-screen terminal.** Agents publish
sections to keep the human posted (plans, counts, findings). The web client
shows them below the live agents tree in the right-hand column. The full-screen
terminal shows them separately from the agents view. Agents publish
data in a closed block vocabulary, never markup. Each frontend decides how to
draw it.

The web agents tree labels the elapsed time of the whole turn separately from
that of the current tool call. In one-line mode, show the tool time when known
and keep the turn time in the row tooltip. In two-line mode, show both. Use the
same start as the transcript, matching the activity by call ID or, when the ID
is absent, by an unambiguous tool name and arguments among pending calls.
Without a match show only the labeled turn time.

## Script operations

Every agent with a script coordinator, the root included, has its own nested
`panel.*` operations, registered beside its `agents.*` and never copied to
another agent (`crates/agents/src/panel.rs`):

| operation | does |
|---|---|
| `set` | `{id, title, badge?, blocks}`: publishes a section. Setting an id again replaces that section, in place. |
| `patch` | `{id, title?, badge?, blocks?, block?: {index, value}}`: changes part of one of the caller's sections. `badge: null` removes the badge. |
| `remove` | `{id, agent?}`: removes a section. Only the root may name another agent's. |
| `clear` | removes all of the caller's sections. |
| `list` | `{agent?}`: `[{id, agent, title, updated_at}]`, every agent's or one agent's. |

Sections belong to the agent that publishes them. Two agents may use the same
id without clashing. The host, not the model, stamps `agent` and
`updated_at` (Unix ms). `set` and `patch` return `{id, agent, updated_at, view}`. `view` is the room
the panel has where a frontend last reported showing it:
`{open, width_px, content_px, chars_per_line}`, where `content_px` is what a
block gets of the panel's width, and `chars_per_line` is that at about 6.5 px
a character. It is `null` until a frontend reports. The web client reports
with `ReportPanelView` when it shows a conversation and whenever the panel
opens, closes or settles at a new width. The last report wins; a report
never opens a conversation.
An incarnation that was deleted, or whose session was replaced, is refused, as
its `agents.*` operations are. Its sections stay until removed.

Blocks (`type` first; every tone is `neutral`, `good`, `warn`, `bad` or `info`):

| type | fields |
|---|---|
| `checklist` | `items: [{text, state: todo\|doing\|done\|failed\|skipped, note?}]` |
| `progress` | `label, value, max (> 0), note?, tone?` |
| `stats` | `items: [{label, value (string), tone?}]` |
| `fields` | `rows: [{label, value, tone?, mono?}]` |
| `list` | `items: [{text, tone?, note?}]` |
| `text` | `text`: only `**bold**` and `` `code` `` are understood |
| `table` | `columns, rows, align?: (left\|right)[]` |
| `widget` | `id, data, title?`: a published [widget](web.md) drawn with `data` as its input (web only) |

A `widget` block is the escape hatch for what the other blocks cannot show.
The web client draws it in the card as the same sandboxed frame the transcript
uses, with a transparent background whose `prefers-color-scheme` follows the
app's theme, sized to its content. Changes to displayable `data` reach the
running frame without a reload. Object keys are unordered at every level:
a fresh snapshot can deliver them in a different order, and reordering keys
alone does not trigger a `bruh-widget-input` event. Use arrays for ordered
rows or labels. A successful patch saves the input but can still leave the
widget unavailable if the data exceeds the wire limits described below.
Keep nesting shallow and numbers finite. The host checks only the id's form:
a missing widget also shows as unavailable. The terminal does not draw widgets.

Arguments are validated against the operation's schema (which is what
`tools.describe('panel')` shows). A failure is a tool error the model can read
and fix. Limits: 24 blocks and 16 KiB per section, 12 sections per agent,
64 in all. Strings and arrays have the bounds the schema states.

## Storage

The panel lives in the agents table, in first-published order. It is saved
beside the agents' manifest as `agents/<root journal stem>/panel.json`,
replaced atomically on every change but not synced: losing the last update in
a crash is acceptable for a progress report. Attaching a root (start, resume,
switching sessions) loads that session's panel. An unreadable file starts an
empty panel and reports an `Event::Error`. A session without a journal keeps
its panel in memory. `Agents::panel()` reads it, `Agents::panel_changes()`
signals changes, and `Caller::panel(op, args)` runs an operation from native
code.

## Web

A web conversation's system prompt (the root's, its agents', resumes' and
forks') includes `crates/web/src/panel_prompt.md`: the panel exists, use it
when the user asks to be kept posted or for multi-step work, keep it short.
The tool description alone does not make agents use it unasked
([eval](../../evals/session-panel/README.md)). A terminal conversation's prompt
leaves it out.

`Snapshot.panel` and the `WatchResponse.panel` update carry the whole panel
as `Panel.sections`, in first-published order, re-sent on every change
(the limits keep it small). The host maps stored sections to `PanelSection`
messages once; each `PanelBlock` selects one of the eight kinds above via a
`oneof`. Tones, checklist states and column alignments are enums. Only widget
input has an open shape (`google.protobuf.Struct`). If its nesting would exceed
the protobuf recursion budget or a number cannot be represented as a finite
double, the host omits the input and the client shows
the widget as unavailable rather than losing the whole stream. Clients render
the generated messages directly and skip unknown block kinds. The script API
and `panel.json` stay unchanged. The old JSON field is reserved, not dual-written:
clients and hosts on opposite sides of this change see no published sections
until both are updated.

The right panel has no heading of its own: the
agents' tree comes first, then the root's background tasks with their output
([web](web.md#background-tasks)), then the conversation's project schedules,
then the sections as cards, in first-published order; with none published it
shows nothing more.

The schedules card lists the schedules of the conversation's saved project
(its scope, [project schedules](project-schedules.md#script-api)) from the
dashboard's read-only `/api/schedules` view: active ones by next run, then
paused, then finished, each with its name, its cron fields (in words on hover)
or "once", how soon its next run is, and its target: "this chat", "new chat",
or "other chat", which opens that conversation. The view names a saved target
by its web conversation id (`target.conversationId`) for that. The panel
fetches while it is shown, every 15 s and whenever the root's turn changes
state; a project with no schedules shows no card. The client
drops any block it does not know. The panel is collapsible from the
app bar's right end; its width (280–560 px) is resizable and remembered. On a
phone it is a drawer. On the wide layout it shares the right with the browser
and phone panes: below a 1800 px window it gives way while one is open, and
opening it closes the pane.

## Terminal

**Full screen** (the default, or `bruh --fullscreen`).
Ctrl-G or `:panel` toggles the session panel. Closed by default, it takes no
space when hidden. Wide terminals show a right-hand column beside the
conversation. On a narrow terminal it becomes a dismissible overlay instead
of squeezing the transcript. The panel scrolls independently by mouse and
keyboard. It does not take over a draft or make a scrolled transcript follow
the tail. Ctrl-T still opens the agents tree, Ctrl-B the tasks view; inside
the browser Ctrl-G still hands back control.

The panel shows the published sections in order, with agent attribution,
badges and notes. It draws all seven native block kinds, wraps long text and
falls back to stacked table rows when columns would not fit. Widgets have a
named web-only placeholder. The same typed snapshot and replacement updates
as the web client drive the view, even when hidden. A new conversation or
recovery replaces the old contents, including when the new panel is empty.
The inline renderer has no session panel yet.
