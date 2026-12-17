# Session panel

**implemented (web).** The session panel is the web client's right-hand
column: the conversation's agents as a live tree, then sections the agents
publish to keep the human posted (plans, counts, findings). Agents publish
data in a closed block vocabulary, never markup. Each frontend decides how to
draw it.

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
`updated_at` (Unix ms). `set` and `patch` return `{id, agent, updated_at}`.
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

`Snapshot.panel` and the `WatchResponse.panel` update carry the whole panel
as `Panel.sections_json`: a JSON array of sections, re-sent on every change
(the limits keep it small). The client draws sections as cards in the right
panel and drops any block it does not know. The panel is collapsible from the
app bar's right end; its width (280–560 px) is resizable and remembered. On a
phone it is a drawer. On the wide layout it shares the right with the browser
and phone panes: below a 1800 px window it gives way while one is open, and
opening it closes the pane.

## Terminal

**planned.** The TUI has no permanent side column. A `:panel` view in the
style of the `Ctrl-T` agents panel, and a one-line summary in the live strip,
are the intended shapes.
