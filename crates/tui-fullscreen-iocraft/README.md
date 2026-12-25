# bruh-tui-fullscreen-iocraft

Prototype B of a full-screen terminal for bruh: `bruh --renderer
fullscreen-iocraft`. Opt-in; the inline terminal stays the default.

It is another client of `BruhService` (RFC 0037). `crates/cli/src/attach.rs`
opens the conversation exactly as for the inline terminal (an embedded host,
or a daemon with `--attach`) and hands this crate the same `link::Start`,
`link::Root` and `Options`. Nothing here reaches core.

## Shape

- `model.rs`: plain state. The transcript is a list of blocks (a message,
  reasoning, a tool call with its result, a note); the viewport is either
  following the tail or pinned to (block, row). Only the blocks in view are
  laid out each frame (`Model::place`), so a 10,000-entry journal costs what
  its last screen costs.
- `blocks.rs`: a block laid out at a width into segments (rows in some
  chrome: plain, the human's panel, a commit/test card), cached until the
  block or the width changes. The rows are the inline terminal's
  (`bruh_tui::kit`: Markdown, highlighting, tool exchanges, script activity,
  diffs, the status bar).
- `ui.rs`: iocraft components. `RowsView` draws styled rows straight into
  the canvas (only the visible ones); `BlockView` frames them with iocraft's
  flexbox (borders, backgrounds, padding); `screen` is the whole frame.
- `lib.rs`: the `App` component. `use_future` pumps the conversation's news
  into the model and coalesces it to at most one frame per 16 ms;
  `use_terminal_events` feeds keys, mouse and pastes; nothing ticks while idle.

## Keys and mouse

- Enter sends, Shift-Enter / Alt-Enter / Ctrl-J add a line, Esc stops a turn,
  Ctrl-C clears the prompt or quits (an owned running turn is stopped first,
  or offered to a running daemon), Ctrl-D quits on an empty prompt.
- Wheel, PgUp/PgDn, Shift-Up/Down, Ctrl-Home/End. Following resumes at the
  bottom; output arriving while scrolled up shows a pill.
- Tab: browse blocks (j/k, Enter opens a script's calls, a tool's whole
  output or reasoning in place, y copies, g/G top/bottom, Esc back).
- Drag selects (copied on release with OSC 52), double-click a word,
  triple-click a logical line, right-click extends, dragging past an edge
  scrolls. The marker at a hovered block's (or code block's) right edge
  copies all of it. Shift-drag is the terminal's native selection; F2 turns
  mouse reporting off altogether.
- On exit the transcript's last rows (`BRUH_FULLSCREEN_PRINT_ROWS`, default
  400, 0 for none) are printed to the normal screen.

## Not here

Panels and pickers (Ctrl-P/S/R/O/T/B/M/N, `:` commands other than plugin
commands and `:q`), agents' views, forks, dictation, the browser view,
secrets prompts, queued-input rows, session switching UI.
