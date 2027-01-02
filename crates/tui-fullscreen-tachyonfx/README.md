# bruh-tui-fullscreen-tachyonfx

`bruh` uses a scrollable alternate screen by default. Run `bruh --inline` for
native scrollback or set `tui.renderer: inline` in the [config](../../docs/specs/config.md#terminal-renderer).
`bruh --fullscreen` switches back for one run. `TERM=dumb` always stays inline.
Ratatui draws the viewport; tachyonfx adds short effects.

Markdown links in assistant messages use native terminal hyperlinks (OSC 8).
Use your terminal's link picker to open them. Copying text keeps the label.

A `✘` beside a tool card’s chevron means the tool failed. Within a script,
a `✘` on an activity row marks a nested failure, even if the script handled
it and returned successfully.

Ctrl-G or `:panel` toggles live session sections, beside the transcript on wide
screens and over it on narrow ones. Scroll the panel with Alt-↑/↓ or the wheel
over it. Terminal prompts do not request sections automatically; ask the agent
to track progress in the session panel. Ctrl-T and Ctrl-B still open the separate agents and tasks views.

## Shape

- **A `BruhService` client like the inline terminal** (RFC 0037). `attach.rs`
  connects it exactly as it connects the inline one, to the embedded host or a
  daemon, and hands it the same `link::Start`, `link::Root` and `Options`.
  `run_embedded` / `run_attached` follow the inline terminal's
  turn ownership: quitting stops a running turn (or offers *(b)ackground*
  beside a daemon), a lost terminal or `SIGHUP`/`SIGTERM` suspends, `SIGINT`
  stops.
- **The inline terminal's rows.** Messages, Markdown, highlighted code, tool
  exchanges, `Explored` rows, script activity rows, diffs, commit and test rows
  come from `bruh_tui::kit`, the same functions the inline terminal draws
  with; this crate adds chrome (panels, cards, the gutter), layout and
  interaction.
- **Blocks** (`blocks.rs`): one per message, reasoning, tool call or note,
  each laid out at a width and cached. A laid-out row knows which logical
  line of its block it shows and which bytes of it. Markdown is laid out at
  the width and once more wide, and the two matched, so a wrapped paragraph
  is one logical line and a code line has no gutter.
- **Virtualized** (`app.rs`): scrolling is an anchor (block, row) or *tail*;
  a frame lays out only the blocks it draws. Resuming a 10,000-entry journal
  lays out what is on screen.
- **Frames** (`lib.rs`): drawn on input at once, on streamed output at most
  every 16 ms, every 80 ms while a turn or an agent runs (spinner, clocks) and
  the host is heard, every 500 ms while the wait to reconnect counts down,
  every 16 ms while an effect runs, and never otherwise. Each frame is wrapped in
  synchronized output (mode 2026).
- **Effects** (tachyonfx): new blocks and newly streamed rows fade in, an
  expanded block sweeps open, the focused block flashes once, the phase pill
  fades when the phase changes, the copy toast fades in and out.

## Colours

Everything is drawn in Tokyo Night's dark 24-bit colours (`theme.rs`);
the finished frame, and the scrollback written on exit, are then adapted
to the terminal (`theme::Output`), detected once before the first frame:

- **Light or dark**: `BRUH_THEME=dark|light`, else `tui.theme` in the
  config, else the background the terminal reports (OSC 11, followed by DA1
  so a terminal that ignores it costs one round trip; at most 1 s), else
  `COLORFGBG`, else dark. Keys typed while that reply is awaited are kept, and
  a reply that comes too late for the first frame is dropped, not typed. On a light background every colour keeps its hue and chroma and has its Oklab
  lightness turned around, so the page is light, text dark, and fades still
  run between the same roles. Unit tests hold text roles to WCAG AA
  (the dimmest metadata to 3.9:1) on every surface in both themes.
- **Depth**: `BRUH_COLORS=truecolor|256|16|none`, else `tui.colors`, else
  `NO_COLOR` and
  `TERM=dumb` (none), `COLORTERM`, terminals known to have 24-bit colour,
  `TERM` (`256`), else 16. 256 colours use the cube and grey ramp, never
  the themed 0–15. 16 colours use the terminal's own text and background
  for tints of the page, a grey by contrast, else the nearest hue. Without
  colour, a cell whose background stood out (a selection, a flash, a pill)
  is drawn in reverse video.

On rows shared with the inline terminal, tool cards adapt named cyan and
red to the theme, except for bold agent names or with the `ansi` syntax
scheme. Full-screen headings and expanded raw output have their own styles.
Other named and indexed colours pass through.
Colours the `palette` section configures for code, syntax and agents are
drawn as written on a light background (`Output::kept`), only approximated
with fewer colours. One equal to a built-in role's or the colour scheme's
colour turns with it: cells do not record where a colour came from.

## Panics

While the alternate screen is up, a panic's message (and its backtrace
with `RUST_BACKTRACE`) is held instead of written into the frame, where
leaving the screen would erase it. It is written to stderr after the
scrollback, or as the terminal is restored when the panic ends the
process. Panics a task catches and survives are held the same way.

## Golden frames

`src/tests/snapshots/` holds each scene's text and style runs at two sizes,
and on light, 256-colour, 16-colour and colourless terminals. Regenerate
with `BRUH_UPDATE_SNAPSHOTS=1 cargo test -p bruh-tui-fullscreen-tachyonfx
snapshots` and review the diff.

## Panels

The inline terminal's panels, through `bruh_tui::overlays`: the same panel
state, drawing and keys and the same calls on the connection, drawn into a
centred card over the dimmed transcript (sized to the panel's content, at
most 85% of the screen, or down to the status bar of a short one where the
content decides no height; the panel's header compacted to one row). Keys go to
the panel until it closes; Esc (where a panel has levels, Esc goes back one)
or a click outside closes it, unless it must be answered, and the composer
has the keys again; the wheel
moves through a panel's rows.

| key | panel |
|-|-|
| Ctrl-P | provider, model and effort (u: quota) |
| Ctrl-S | saved sessions (/ search) |
| Ctrl-K | skills |
| Ctrl-M, `:mcp` | MCP servers |
| Ctrl-B | background tasks |
| Ctrl-T | agents; Enter opens the selected conversation |
| Ctrl-R | tool outputs |
| Ctrl-W in an empty composer, `:diagnostics` | diagnostics: notices, retries and errors in full, counted on the status bar |
| F1, `?` in an empty composer | keys |

`:` in the composer is the command line, with the inline terminal's commands
(`:compact`, `:effort [level]`, `:name [text|-]`, `:cd`, `:pwd`, the panels,
`:secrets`, `:q`) and the plugins' (`:goal`), whose answer goes into the
transcript; Tab completes and the composer's last row lists what fits.

Enter in the agents panel or `:agent NAME` shows that agent’s conversation.
The row above the composer names the recipient and its remote computer, if
any. Enter sends to that agent. Esc or `:root` returns to the root without
stopping its turn. If the agent disappears, press Enter again to confirm
sending a remaining draft to the root.

Ctrl-P signs in to a provider that wants a login, and a turn that fails for
want of one offers it. The sign-in stays until Esc; a click outside does not
close it.

A secret approval or vault unlock an agent waits for opens its prompt by
itself, once no other panel is open. It stays until it is answered; the draft
is kept.

At the root, Ctrl-F or `:fork` saves a new conversation with its history and
opens it. The original conversation can keep running. When you return
to it with Ctrl-S, its unsent draft is restored.

## Browser

Ctrl-N or `:browser` opens the conversation’s browser. Press `o` to start
Firefox if needed. Click the page or press `c` to take control. Ctrl-G
hands control back; Ctrl-N closes the view and restores the composer.

`:browser-profile` lists Firefox profiles. Selecting one, or running
`:browser-profile <name-or-path>`, authorizes fresh private copies for
future Firefox launches. `:browser-profile --unlink` revokes future
access to the source while keeping the imported copy. These commands do
not change an already-open browser.

## Chrome

Every row earns its place: the transcript, one blank row, the composer card
(a padding row, the text, and a last row that only says something while
dictating: the clock and its keys; while the daemon is not reached: the wait
for the next attempt; while a turn runs: a pulse, its time, the running tool,
Esc interrupt at the root; or while typing a `:` command: what fits), and the status bar.
Above the composer, as inline: a row for each of up to three agents at work,
then up to three messages and settings that wait for the running turn. The
status bar names every agent with its state, or counts them, and counts
background tasks, as far as there is room; it shows settings
asked for as `(pending)`, and the remote computer the root's calls run on in
place of the directory. No permanent key
hints: F1 has them; the empty session points at it.

## Startup

After signal handlers are in place, `early_frame` paints the shell before
opening the conversation. The first transcript frame reuses that screen.
Dropping it restores the terminal even if startup fails. An empty root
conversation shows the model and reasoning effort (`default` if the level
is unknown). Ctrl-P opens the picker. Queued settings say `(pending)`.

## Interaction

| | |
|-|-|
| wheel, PgUp/PgDn, Shift/Ctrl-↑↓ | scroll (a wheel notch eases over frames; a high-resolution wheel scrolls a row per event) |
| Ctrl-Home / Ctrl-End | top / follow the end |
| drag | select (auto-scrolls past an edge), copied on release (local clipboard, or an OSC 52 request over SSH or if unavailable) |
| double / triple click | word / whole logical line |
| right click | extend the selection (Shift-click where the terminal reports it) |
| `⧉ copy` on a code block, `⧉` on a hovered block | copy that code block / the whole block |
| click on a tool heading, `▸` | expand / collapse in place |
| ↑ / ↓ in the composer | a line up or down, then through the messages sent |
| Tab, then j/k, Enter, y, c, g/G | keyboard focus in the transcript |
| Tab then /, or `:find TEXT` | find in the transcript; Enter selects, n/N next/previous, Esc leaves the draft alone |
| Shift + drag | the terminal's own selection |
| Alt-M | mouse reporting off (native selection and scrolling; ↑/↓ scroll instead of recalling) and on |
| Ctrl-L, `:redraw` | paint the whole screen again |
| Esc | clear the selection, return from a child, or stop the root turn |
| Ctrl-C / Ctrl-D | clear the composer or quit / quit when it is empty |

On exit the transcript's last 2,000 rows are written to the normal screen
(`BRUH_FULLSCREEN_SCROLLBACK`: a number, `all` or `0`).

## Not here

`--think` expansion, status palette
customization,
`:delivery`, `:scripts`, images, the script call log past what a result itemized
(`ListExecutionCalls`).
