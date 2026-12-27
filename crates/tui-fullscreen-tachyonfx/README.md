# bruh-tui-fullscreen-tachyonfx

`bruh --fullscreen` opts into a scrollable alternate screen. The default
terminal stays inline. Ratatui draws the viewport; tachyonfx adds short effects.

Markdown links in assistant messages use native terminal hyperlinks (OSC 8).
In Foot, press Ctrl-Shift-I to choose a link. Copying text keeps the label.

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
  every 16 ms, every 80 ms while a turn runs (spinner, clocks), every 16 ms
  while an effect runs, and never otherwise. Each frame is wrapped in
  synchronized output (mode 2026).
- **Effects** (tachyonfx): new blocks and newly streamed rows fade in, an
  expanded block sweeps open, the focused block flashes once, the phase pill
  fades when the phase changes, the copy toast fades in and out.

## Panels

The inline terminal's panels, through `bruh_tui::overlays`: the same panel
state, drawing and keys and the same calls on the connection, drawn into a
centred card over the dimmed transcript (sized to the panel's content, at
most 85% of the screen; the panel's header compacted to one row). Keys go to
the panel until it closes; Esc (where a panel has levels, Esc goes back one)
or a click outside closes it and the composer has the keys again; the wheel
moves through a panel's rows.

| key | panel |
|-|-|
| Ctrl-P | provider, model and effort (u: quota) |
| Ctrl-S | saved sessions (/ search) |
| Ctrl-K | skills |
| Ctrl-M, `:mcp` | MCP servers |
| Ctrl-B | background tasks |
| Ctrl-T | agents |
| Ctrl-R | tool outputs |
| F1, `?` in an empty composer | keys |

`:` in the composer is the command line, with the inline terminal's commands
(`:compact`, `:effort [level]`, `:name [text|-]`, `:cd`, `:pwd`, the panels,
`:q`); Tab completes and the composer's last row lists what fits.

Ctrl-F or `:fork` saves a new conversation with the current history and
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
(a padding row, the text, and a last row that only says something while a
turn runs: a pulse, its time, the running tool, Esc interrupt; or while
typing a `:` command: what fits), and the status bar. No permanent key
hints: F1 has them; the empty session points at it.

## Startup

After signal handlers are in place, `early_frame` paints the shell before
opening the conversation. The first transcript frame reuses that screen.
Dropping it restores the terminal even if startup fails.

## Interaction

| | |
|-|-|
| wheel, PgUp/PgDn, Shift/Ctrl-↑↓ | scroll (a wheel notch eases over frames; a high-resolution wheel scrolls a row per event) |
| Ctrl-Home / Ctrl-End | top / follow the end |
| drag | select (auto-scrolls past an edge), copied on release (OSC 52) |
| double / triple click | word / whole logical line |
| right click | extend the selection (Shift-click where the terminal reports it) |
| `⧉ copy` on a code block, `⧉` on a hovered block | copy that code block / the whole block |
| click on a tool heading, `▸` | expand / collapse in place |
| Tab, then j/k, Enter, y, c, g/G | keyboard focus in the transcript |
| Shift + drag | the terminal's own selection |
| Alt-M | mouse reporting off (native selection and scrolling) and on |
| Esc | clear the selection, stop the turn |
| Ctrl-C / Ctrl-D | clear the composer or quit / quit |

On exit the transcript's last 2,000 rows are written to the normal screen
(`BRUH_FULLSCREEN_SCROLLBACK`: a number, `all` or `0`).

## Not here

Provider sign-in from the picker, viewing another agent's conversation,
secrets, dictation, prompt history, `--think` expansion, status palette
customization, setting the window title,
`:delivery`, `:diagnostics`, `:scripts`, plugin commands, queued-message
previews, images, the script call log past what a result itemized
(`ListExecutionCalls`).
