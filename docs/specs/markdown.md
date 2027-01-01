# Streaming Markdown

A model's prose is Markdown and arrives a few characters at a time. Ordinary
terminal updates are append-only: once a row is written it belongs to the
terminal's scrollback. A settled resize may replace that entire display from a
retained, width-independent transcript (below); ordinary streaming never revises
it. Markdown reaches backwards — `Title` becomes a heading when `===` arrives under it, a list becomes loose when a blank
line appears inside it, a paragraph's last row rewraps with every word.

So there is exactly one question, and everything else follows from the answer:

> **Which rows can never change again?**

`bruh-md` answers it. It has no idea what a terminal is.

## Conversation layout

The TUI groups the transcript by human input, not by provider round trip. Each
accepted human message starts a shaded, full-width `YOU · N` block. The body
keeps the editor's literal text projection and continuation indent. Assistant
prose remains unboxed Markdown at the full terminal width, on a shaded background,
preceded by a muted `BRUH · N` heading. The heading appears once per human turn,
including visible reasoning. Resuming prose after tools, provider rounds, runtime
asides or background wakeups adds a section separator, not another copy of the
same numbered heading. A newly accepted human input earns the next heading.
Empty deltas and hidden reasoning do not create headings.

Turn numbers count durable human inputs in the session journal. Replay seeds
its counter from the inputs preceding the retained history, so compaction and
session switches do not count summaries or provider requests as human turns.
Runtime notifications and compaction checkpoints have explicit message origins;
they are labelled `RUNTIME` and `CONTEXT`, never `YOU`. Legacy user items without
an origin retain their historical interpretation as human input.

Tool request/result pairs use compact, indented secondary rows. Bash command
previews use up to 512 display columns rather than a fixed 100-character prefix,
so environment setup need not hide the actual command. Running rows are fitted
to the available terminal width after adding their spinner, duration and computer
badge; overflow gets an ellipsis without splitting a grapheme. A running row's
duration counts from the call's `started_at_ms` stamp when it has one (web.md),
so a terminal that attaches or reconnects mid-call shows how long the call has
really been running, not how long it has been watching. Agent activity
rows follow the same width rule. Settled command previews wrap in scrollback,
with the 512-column ceiling preventing huge inline scripts from dominating it;
the complete command remains in the journal. Wrapped tool output and command
continuations keep their secondary indentation/gutter instead of restarting at
column zero. Live pending offers and display-ledger replay share this layout,
retiring only accepted source bytes; a rejected resize layout never becomes the
retained source. At tiny widths the gutter shrinks to leave room for content.

Literal tool-result previews show at most three logical lines, each clipped to
120 display columns with an ellipsis. Failed exploration commands keep the last
three lines under the same width bound. A single compact JSON line must not
bypass the preview limit by wrapping into hundreds of terminal rows. These are
presentation limits only; tool-level output caps and the model's result do not
change.

Ctrl-R or `:outputs` opens a read-only alternate-screen tool-output viewer for
the viewed conversation, starting at its latest completed result. Left/right
select earlier/later results; up/down, PgUp/PgDn and Home/End scroll the full
wrapped arguments and retained result text. Esc, q or Ctrl-R closes it. Control
characters are displayed safely, not executed. The viewer includes live and
restored results, including results hidden by compact exploration presentations.
“Full” means the retained result: it cannot recover bytes discarded by a tool's
own cap, or expand image attachments. The draft and running work are unchanged.
Opening and closing at the same size neither rewrites nor clears native
scrollback; resizing follows the existing panel-return resize policy.

A command shown as written (`❯ bash …`, running, finished or failed) is coloured
as bash by the same tree-sitter highlighter and `palette.syntax` scheme as code
in edit presentations: command names `@function`, flags `@constant`, strings and
heredoc bodies `@string`, variables `@property`, keywords, operators and
comments by their groups; anything the grammar leaves uncaptured is drawn in the
terminal's default colour. Colour, and the line breaks of a long one-liner
below, are the only changes to the command's text. A
multi-line command keeps its lines: the first follows the tool name on the
heading, and each later line is a row of its own under a dim `  │ ` gutter, so a
heredoc or a loop reads as written. At most 12 lines are shown, each up to the
same 512-column ceiling, then a dim `… N more lines`. Rows longer than the
terminal word-wrap in scrollback like any other row; running rows are clipped to
the viewport instead. Where a call can only take one row — a call with no
result, or a request shown on its own — its lines are joined with spaces as
before, still coloured. The exploration presentation (`❯ Read …`, `❯ Explored`)
replaces the command line and is not affected. The plain renderer prints
commands uncoloured.

A long one-liner is laid out one command per row. Half of recorded bash calls
are a single line over 120 columns chaining several commands with `;`, `&&` or
`||`, which wrap at arbitrary spaces. So a command written on one line (a
trailing newline aside), wider than 100 columns, with at least two commands at
its top level, is broken where the shell itself separates them: each `;`, `&&`,
`||` and background `&` stays at the end of its row and the next command starts
the following row, so the rows read as the command was typed. A trailing `;` or
`&` stays on the last row.
Only the program's own top level, and the `&&`/`||` chains in it, are split —
never a string, a `$(…)` or backtick substitution, a subshell, a `{ }` group, a
loop, `if`, `case`, a function, or between the stages of a pipeline. The parse is
tree-sitter-bash's, which hangs a pipe or redirection written after a chain's
last command on the whole chain (`cd x && make 2>&1 | tail` as
`(cd x && make) 2>&1 | tail`, where bash reads `cd x && (make 2>&1 | tail)`); a
chain is opened up there too, and the pipe or redirection stays on the row of
the command it follows. An `&&` reached through nothing but chains, pipelines
and redirections lies outside every quote, substitution and group, so bash
reads it as joining two commands however the grammar shaped the tree. Each row is
a verbatim slice of the command, ending with its separator; only the blanks after
a separator are dropped, and a line break after any of these four means what the
blank did, so the rows copied together are a script bash runs the same way.
Colours are the one-liner's own, separators included, cut at the breaks. A command that parses with an error or a missing node, holds
a heredoc, has a `;;` outside `case`, a row ending in a backslash, or anything
between its commands but blanks and those separators is shown as written. Split
rows take the gutter and the 12-row cap of a multi-line command; a one-row form
shows the line unsplit. Only the display changes: the journal and the model
keep the command as written, and the plain renderer prints it raw.

The TUI updates
usage in the live status bar after each response and appends a muted per-step
usage/timing line, including TTFT when known and overall request throughput
(output tokens divided by full request elapsed time, not generation speed). It also prints
one aggregate usage/time/tool-count footer at the end of the work for a human
input (or before a queued human input takes over). Background wakeups continue the current turn
number. Turn numbers appear only in transcript headings, not in the status bar.
Restored history has the same headings and tool rows; it does not invent elapsed
times or usage footers that were not stored with the items. Step metadata stays
muted and indented; background task completions align with tool headings, and
code-execution collection hints use the same secondary metadata style. The idle
live region has only the prompt, status bar and command/message row: no empty output placeholder
separates a finished footer from the prompt. A new human block likewise has no
leading blank separator; its background and heading mark the boundary. Active
output still uses the existing held-row rules to avoid moving the status bar.

`palette.turns.user` and `palette.turns.bruh` are separate pools of `#rrggbb`
background colours. Omitted pools use the built-in restrained dark tints; an empty
pool disables that role's background, and one colour gives a constant background.
Selection favours perceptually distinct adjacent blocks, across both roles. Start
searching each pool at `(N - 1) % pool.len()` (the first colour before any human
turn); take the first candidate at least 0.06 away from the preceding shaded block
in Oklab distance. If none meets that heuristic, take the most distant candidate,
with rotated pool order breaking ties. No colours outside the pool are invented.
Neutral asides and unshaded roles do not erase the previous shaded background.
Provider rounds, tools, runtime wakeups, redraws and resize replays never advance
the selection.

A human turn pins both selected backgrounds: the user's is chosen against the
last displayed shaded block, and Bruh's against that user background (or the last
shaded block if user shading is disabled). Palette reloads affect subsequent human
turns, not a half-written answer or already displayed history. Reopening a session
reruns selection over retained history with the current pools and durable human-turn
count as the search offset; a compacted-away predecessor is unknown. Within a
running frontend the display ledger retains the chosen colours. Bruh
headings, Markdown (including blank rows), visible reasoning, tool rows and work
footers share that turn's Bruh background. Semantic foregrounds and emphasis remain
intact. Runtime/configuration asides, queued input, the editor and status bar are
not part of those shaded blocks. Backgrounds fill each physical row after wrapping,
including its unused right-hand columns, without storing padding in the source or
reducing Markdown's available width.

All headings, panels and footers are appended through the existing transcript
path. A streamed heading shares one insertion with the delta's stable rows,
after updating the open Markdown tail; inserting chrome against an obsolete
preview must not create a separate intermediate frame. Nothing repaints,
recolours or fades earlier turns. Native scrollback, Markdown commitment and
live-region resize rules are unchanged.

A session change replaces this terminal's transcript and open Markdown with the
new watch snapshot. A fork's initial snapshot is based on committed replay, not
the source's streamed text or reasoning. Inherited usage is historical; it does
not supply the fork's current context measurement.

## The seam

```
bruh-core  ──Event::TextDelta──▶  frontend  ──&str──▶  bruh_md::Doc
                                     ▲                      │
                                     └────── Vec<Row> ──────┘
```

`Row` is a list of `Span { text, style, link }`; `Style` carries `bold`, `italic`,
`dim`, `strike`, `underline` and an `Option<Color>` from a closed seven-colour enum.
`link` is an optional complete Markdown destination, shared across its styled
and wrapped fragments. It is semantic metadata, never an escape sequence.
No ANSI, no ratatui, no `Line`. A frontend maps `Style` onto whatever it draws
with — `bruh-tui`'s mapping is `view::md_style`, some twenty lines — and a
planned GUI writes its own without touching anything else. The core is not
involved: it emits deltas and never learns that anything renders them.

## The API

```rust
let mut doc = Doc::new(width);
for delta in deltas {
    let permanent = doc.push(delta);   // rows that can never change again
    scrollback(permanent);             // append and forget
    live(doc.tail());                  // redraw every frame, keep nothing
}
scrollback(doc.finish());              // whatever is still owed
```

- `push` returns rows that are final. A frontend appends them and forgets them.
- `tail` is the rest, rendered as well as it can be *right now*. It is redrawn
  every frame and must never be appended to anything.
- `finish` closes the document. `render(text, width)` is the same thing in one
  shot, for a message that never streamed and for a resumed session.
- `checkpoint` records a width-independent committed frontier. `replay(from, to,
  width)` lays out that interval again without advancing the document; the default
  checkpoint is its beginning. Keep the document to rebuild native history.

`Doc` holds the text and the whole-block boundary `sealed`:

```text
 text ──────────────────────────────────────────────
 │ permanent, already handed out │ open region      │
 0                          sealed                len
                                │ emitted │ tail   │
```

`emitted` is non-empty while a code fence streams line by line and while
completed rows leave an open list. List source stays on the open side of
`sealed`; a second source offset records which prefix produced `emitted`, so the
parser retains every ancestor container (below). After a width change, the
witness rows are rendered again from exactly that committed source prefix.
Keeping the old physical row count would repeat already-written rows on a shrink,
or swallow unfinished content on a grow.

## The invariant

For any way of splitting the same text into deltas:

```text
concat(push(δ₁), push(δ₂), …, finish()) == render(whole text)
```

Byte for byte, style for style. Stronger, and what is actually asserted at every
step: **what the transcript has been told is permanent is always a prefix of the
finished document.**

It holds for two reasons, and they are different in kind:

1. **Rendering is distributive over a block boundary.** Every top-level block is
   preceded by a blank row — not separated by, *preceded*, including the first —
   so `render(a) ++ render(b) == render(a ++ b)` whenever the cut is at a block
   boundary. Wrapping is greedy and left to right, so appending text can only
   ever change the last row of a block.
2. **Every cut is verified before it is acted on.** `Doc` renders the head, the
   tail and the whole region, and only commits if the two sides really do
   concatenate to the whole and the head really does start with the rows already
   handed out. `Doc::refused()` counts the times that check said no; it is zero
   on everything this crate is tested against.

Verification catches a cut that is wrong *now*. It cannot catch one that a later
append makes wrong — that is what the rules below are for, and the fuzz tests
are how we know they hold.

## The rules

`seal::boundary` cuts at the start of the **last top-level block**: a block that
has started at top level proves every block before it has closed. That is most
of what omp's `stableBlockBoundary` needs a hand-written continuation check for,
and the parser's own nesting gives it for free — while a list can still take
another item, that item is *inside* the list, so the list is not a previous
block, it is the last one.

Then, in order, a cut is refused when:

| Refused when | Because |
| --- | --- |
| there are fewer than two top-level blocks | there is no closed block yet |
| the cut is at the end of the text | the next byte is unknown, and more are coming |
| the head does not end with a blank line | `Title` + `\n===` is a heading, `a` + `\n- b` is a list; adjacent blocks are one append from being a different pair |
| anything but whitespace sits between the two blocks | a link reference definition emits no events, so a cut there would render the block it belongs to before it is complete |
| the tail's first line starts with `[` | it may still become a definition |
| the previous block is a list the tail could continue | `7` is a paragraph until `. ` lands and makes it item two of the list above, renumbering it — the hazard omp's `listMayContinueAt` exists for. Our version reads the list's own marker and asks whether the tail's first line could be one |

## Partial sealing: blocks that cannot wait

A fenced code block can contain hundreds of lines. Nothing inside it is
reinterpreted later: the info string is on the opener, the opener is already
complete, and the closing fence adds no row. A newline-terminated line of code
is therefore final the moment it arrives, and `seal::open_code_prefix` offers
it.

Syntax colouring is the one exception, and verification absorbs it. A
`Highlighter` (below) sees the whole block so far, and a later line can in
principle recolour an earlier one; `seal_open_code` then finds that `head` is no
longer a prefix of `whole` and refuses, so the line stays live a little longer.
No transcript ever disagrees with itself.

Lists have the same pressure problem, including a numbered item whose body is
itself a sequence of bullet paragraphs and fenced examples. Waiting for the
next outer item lets those completed inner blocks crop each other, then makes
them all reappear at once.

A completed list prefix may therefore leave the live region at an item boundary
or a boundary between direct child blocks in an item. The newest safe candidate
wins; an unfinished fence opener must not hide a safe boundary before it. The
source is **not split** there. `Doc` keeps parsing the whole list and skips the
rendered rows it has already handed out, preserving bullet, nesting, and source
numbering context. The same rule applies recursively to directly nested lists.
A candidate is safe only when every containing list already parses loose in the
source prefix. There is one smaller safe case: a tight prefix containing one
one-block item, because becoming loose can add spacing only after those rows.
The final open branch stays live, as does a nested list followed by a sibling
that could still turn into another item of that list. Adjacent blocks need a
complete first line before they prove a boundary; otherwise a partial fence
opener could still become paragraph text. A blank line already prevents that
merge. A marker arriving as `2`, `.`, ` ` is retried as it forms, rather than
waiting for the next item's entire first line.

Each ordered marker owns its hanging indent; markers are not padded to the width
of a later marker. Thus `9.` cannot move when `10.` arrives. Bullet markers and
discontinuous ordered source need no special split rule because their source
and ancestors remain intact.

Partial emissions are verified before they are committed: the new
rows must extend the rows already handed out and remain an exact prefix of the
whole open region.

Blocks without a safe incremental prefix are *cropped in the live region* —
the end shows, because that is where the writing is — and lands in scrollback in
full when the block closes. Nothing is lost and no row is written before it is
final.

Top-level tables emit their header and first body row once that body row is
newline-complete, then emit each completed body row incrementally. The source
stays intact, as with list prefixes, so alignment and parser context survive.
Column widths initially use the header and first completed body row, with spare
terminal columns distributed across the cells to leave room for later values.
Widths then stay fixed between resizes; later wider cells are clipped rather than
moving rows already in scrollback. This sampling rule is independent of delta
boundaries. A resize rebuild samples all completed rows received so far and uses
that layout for both replay and subsequent streaming. An incomplete body row
stays live and cannot be committed by a closing pipe alone.

Until the first body row completes, `Doc::tail_sticky()` keeps the uncommitted
header visible if the live region must crop. After that, the header and completed
rows are already in scrollback; long tables no longer hide their middle rows or
expand as a whole at block closure. Partial emissions are verified against the
same frozen layout before they become permanent.

## Optimism, and where it is allowed

While a paragraph is half-written its markup is too: `hel**lo wor` is a bold run
whose closing delimiter has not arrived. `Doc::tail` closes those delimiters
optimistically, so text becomes bold as it lands instead of flickering between
plain and bold. An unmatched delimiter with nothing after it yet is hidden
rather than closed — there is nothing to style, and showing it shows punctuation
the reader did not write.

This is allowed **only in the tail**, which is redrawn every frame. `finish` is
exact: if nothing ever closed the run, the transcript gets the literal
asterisks, because the transcript agrees with the text and not with a guess.

The parser's flanking rules do the hard part. `2 * 3 = 6` is not an unclosed
emphasis, because `* ` was never an opener.

## Definitions, carried forward

`[foo]: http://x` is the one construct that reaches *backwards*: it emits no
events, occupies no rows, and resolves `[foo]` everywhere in the document —
before it as well as after. A cut with the definition on one side and a use on
the other would render the use as literal brackets.

The first answer was to refuse such a cut and hold the whole region. It is
correct and it is a trap: a definition near the top of a long message stops the
transcript growing at all, and the region is re-rendered every frame.

So instead `Doc` keeps the definitions it has sealed, verbatim, as the parser's
own spans, and prepends them to the open region before rendering it. They
contribute no rows, so nothing moves and nothing costs. A cut is verified
against the state it will actually produce — the tail rendered *with* the
definitions the head is about to hand over — because verifying anything else
would refuse every cut a definition sits in front of.

What is left is one case: a definition that arrives *after* the paragraph using
it has already been sealed. Those rows were written before the fact that would
have changed them existed. omp has the same limitation for the same reason, and
`a_late_reference_definition_is_the_one_known_divergence` pins it, so it is a
known cost rather than a surprise.

## Hostile input

Model output is not trusted input, and neither is its line endings.

- **CRLF.** `\r\n` is a line ending. Reading only `\n` when looking for a blank
  line meant *nothing was ever sealed* — a whole message stayed live, and the
  Unix-only corpus could not see it. A lone `\r` deliberately does not count:
  CommonMark calls it a line ending, the parser treats it as a break inside a
  paragraph, and this has to agree with the parser rather than the spec. The
  cost is that a lone-CR document never seals, which is right — to the parser it
  is one block, and one block is never cut.
- **Tabs** become four spaces. A tab is worth one to eight columns depending on
  where the row starts, so a row containing one is not the width this crate
  measured it as, and the promise that no row is wider than the terminal would
  be false.
- **C0 controls** become their Unicode pictures: `␛`, `␇`, `␀`, `␡`. An escape
  sequence in a message would otherwise set colours, move the cursor or clear
  the screen *for real*. A stray `\r` — the tail of a CRLF inside a code block —
  is dropped rather than sent to column one.
- **A prefix wider than the row.** Nested six deep in twelve columns, the indent
  alone fills the line. The indent is the less interesting half, so it is eaten
  from the left and the content keeps two columns.

## Cost

The live projection is lazy and cached inside `Doc`: unchanged text at the same
width is not parsed or laid out again when input, status, or a palette update
redraws the UI. `tail_rows()` borrows the cached rows; `tail()` remains the owned
copy for callers that need one. Sticky-header metadata is cached separately and
only computed if requested. `push` and `finish` invalidate both caches; a width
change also invalidates them after retaining the same source boundary. Setting
the current width is a no-op. The cache contains terminal-neutral Markdown
styles, not palette colours, so visible rows always use the latest palette.

The TUI selects the sticky header, omission marker, and newest rows before
cloning rows or converting them to terminal lines. That projection work is
bounded by the live row budget, not the size of an open table or paragraph.
The first layout after a change still parses the complete open region: this is
not windowed parsing, and neither sealing nor committed scrollback changes.
`unchanged_live_markdown_redraw_cost` is an ignored, offline performance probe
for repeated redraws of long open tables, paragraphs, and code fences; it has
no wall-clock pass/fail threshold.

Per delta: one byte scan. Whole-block cuts are only possible where content
follows a blank line, so `Doc` watches for exactly that transition. New lines and
their marker prefixes also probe for a list boundary, stopping once ordinary
body text starts. Each line inside an open fence probes for a code prefix.
Candidate scans and verification renders are bounded by the open region. For
lists that region retains the complete list until the block closes: dropping
its source would also drop inherited looseness, which later nested content can
still need.

Everything is bounded by the **open block**, not by the message. `pulldown-cmark`
is a linear pull parser, so none of omp's windowed-lexing machinery
(`LEX_WINDOW_BYTES`, probe lexers, doubling) has an equivalent here. A 124 KB
message in 20 000 deltas, redrawing the live region on every one of them, takes
about 650 ms in a debug build; `a_long_message_does_not_get_slower_as_it_grows`
is the guard.

## What renders

Paragraphs, ATX and setext headings, fenced and indented code, blockquotes,
tight and loose lists (bullet and ordered, nested, with task boxes), thematic
breaks, GFM tables (fitted to the width, truncated with `…` rather than
overflowed), HTML shown as the raw text it is, and inline emphasis, strong,
strikethrough, code spans, links and images and autolinks. The semantic theme
lives in one block of constants at the top of `render.rs`; frontends map those
semantic colours to their display palette. The TUI can override the code colour
through `palette.markdown.code` without changing the rendered row structure.

**implemented.** A fenced block whose info string names a language (its first
word: `rust`, `rust,ignore`, `go title="x"`) is coloured by an optional
`Highlighter` passed to `render_with` or `Doc::with_highlighter`. The seam is
names, not colours: the highlighter returns byte ranges and Neovim group names
per line, which arrive as `Color::Syntax("@keyword")`, and the frontend maps
them through its colour scheme — the TUI's `palette.syntax`, so a scheme change
repaints them. Bytes no group covers are uncoloured rather than code-green. An
unknown language, a fence without one, or indented code keeps the plain code
colour. The TUI's highlighter is tree-sitter, shared with `edit`
presentations, and keeps the last few blocks it highlighted: streaming renders
one block several times per delta.

Rows are never wider than the width they were rendered at. That is asserted for
every block type at every hostile width, because a row wider than the viewport
is a corrupt screen rather than an untidy one.

## Frontends

Markdown links render their labels, not an appended raw destination. Autolinks
keep their URL as the label. Destinations survive nested styling, wrapping,
table fitting, streaming commitment and width-independent replay. Agents and
journals continue to contain ordinary Markdown; the core and Markdown renderer
never produce terminal escapes.

The TUI carries these destinations alongside its styled lines and emits OSC 8
only after layout. Inline output and exit scrollback use the terminal row
encoder. Fullscreen assistant messages use a final pass over visible cells
after effects, before the terminal diff. Both encoders share target validation
and column mapping. Every linked fragment carries the complete
destination, so a terminal can open a long URL without reconstructing it from
hard-wrapped rows. Links end before padding, gutters, unrelated text and cursor
movement. The encoder accepts `http`, `https`, `mailto` and `file` destinations
of at most 8 KiB, rejecting controls, whitespace and other schemes rather than
writing them to the terminal or truncating the target. Plain stdout stays raw,
and other frontends choose their own link representation.

**`bruh-tui`** streams prose through a `Doc`, and renders finished items and
resumed sessions through `render` — one implementation, so a message looks the
same whether it was watched arriving, reprinted from an item, or replayed from a
session file. The live region gives the open block every row left after the
prompt, status bar and command line (twelve at the normal maximum), and shrinks
back when the block lands. Only a block larger than that window is cropped. A
smaller extra cap is forbidden: it makes rows disappear even while the region
still has unused space, then reappear when the block lands.

The region **starts against the bottom of the screen**, and its last two rows
are always the status bar and the command/message line. Ordinary editing keeps
that placement. Preserve-mode resize recovery follows the existing live origin
instead of moving transcript to force bottom alignment; a full rebuild restores
the frame against the new bottom edge. Growing is
free: it takes the rows below and the screen scrolls exactly as printing a line
would. Giving rows back is not — a shrink keeps the region's top where it is, so
it lifts the command line off the bottom row and leaves a dead band there that
only an insertion above the region can close. So rows are handed back only in
the same breath as the lines that take them, at most one row per inserted line,
and everything else is *held*: blank rows above the prompt, given up as output
arrives. A keystroke inserts nothing, so a prompt that stops needing rows — a
recalled multi-line message replaced by a one-line draft, a cleared paste, a
colon command collapsing a wrapped line — holds all of them rather than moving
the bar. The blank band above the prompt is the visible cost, and the next line
of output pays it off.

The following placement and recovery rules describe ordinary frames and the
non-destructive `preserve` resize mode. Default resize recovery instead rebuilds
the retained display transcript at a known origin (below).

The TUI disables terminal autowrap for live-frame paints and restores the normal
mode when it leaves. Anchored transcript insertion temporarily enables it
for finished rows, as described below. The frontend already wraps every row
and positions every cell; allowing a terminal to mark full-width paints as soft
wraps gives it a second, incompatible layout pass on resize. In particular, a
terminal may otherwise reflow finished transcript cells and replaceable live
cells as one line before the frontend receives `SIGWINCH`, leaving blanks,
fragments, or erased rows. Autowrap-off alone is not enough for Kitty: it still
reflows long physical rows and can clamp the cursor independently of their new
position. The live frame's origin is therefore also marked with OSC 133's
redrawable prompt hint, so supporting terminals preserve that replaceable region
rather than reflowing it as finished output. The hint is renewed at the actual
viewport origin after insertion, and ended on exit. Moving there, marking it and
returning to the caret are flushed together, without exposing an intermediate
cursor position. Unknown hints are ignored.
The live frame's origin is also stored with DECSC. Preserve-mode resize recovery
restores that saved position before querying it. Foot reflows individual live
rows even with autowrap disabled: the caret can move several rows away from the
origin when a wide draft becomes narrow, so subtracting its old row offset is
wrong. The saved origin follows that reflow independently.

Foot clamps a saved origin that moves above the resized viewport to the **last**
row, not the first. A painted live frame of more than one row cannot start there.
Recovery treats that report as a clipped origin at row zero, clearing the visible
old frame before reserving any new rows. Otherwise reserving rows from the bottom
scrolls the old prompt and status bar into permanent history. This rule applies
only while a live frame is actually present: a cleared frame during insertion,
initial placement, or an alternate-screen panel can legitimately have a bottom-row
origin. Publication tracks whether a complete live paint or a clear/reservation
last reached the terminal, not just whether the layout has cached live rows.

Foot additionally pauses PTY reads during its debounced interactive resize,
then reflows before consuming queued application output. Any terminal can consume
queued output after a resize, even without that explicit debounce. An ioctl check
before writing cannot protect absolute coordinates interpreted later. There is
therefore no absolute-position fallback based on `TERM`: ordinary live paints
restore the saved origin (or Kitty's cursor-relative origin), clear downward and
paint full rows using only relative vertical movement. They never resave an
origin from old absolute coordinates, and cursor-down movements cannot scroll
live furniture into history. Finished rows replace the cleared live region by
ordinary CRLF output, with autowrap temporarily enabled so a queued wide row is
not clipped if consumed in a narrower terminal. Reserving the live height and
saving the new origin are also relative; autowrap is disabled again before that
save. Ratatui still lays out and styles every row, but does not emit absolute
cell diffs or scrolling-region boundaries on this path. Settled resize recovery
uses the same relative clear-and-reserve transport: its bytes can also wait in
the PTY across a second reflow, even after a successful cursor query. The query
is a layout snapshot, not permission to clear or save at absolute old rows.
Recovery reserves space below the terminal's current live origin, scrolling
finished output upward only when needed. It does not push the transcript down
to force bottom alignment when a terminal adds spare rows below the old frame;
preserving the transcript and one live frame takes precedence over that alignment.

Kitty's marked-prompt path is different: it copies the entire marked block back
relative to the *active cursor* after reflow, but does not relocate DECSC to match
that copied block. A resize can happen after a validated write but before those
bytes are consumed: painting at the old absolute rows then strands the copied
prefix as apparent history. In a direct `TERM=xterm-kitty` session, ordinary
paints, height changes and history insertions locate the origin by moving up from
the active cursor by its last written row offset. They clear and paint using
relative movement, just like Foot's transport, but must not restore a stale DECSC
at entry. Once located, the origin is saved for movement within that frame.
Recovery queries the active cursor and subtracts the same offset (clamped at the
top), matching Kitty's block-copy rule. Its replacement clear and reservation
also locate the origin relative to that cursor, not the query's absolute row.
Offsets track accepted writes, not just
completed live frames: insertion, blank reservation and suspension for a panel
leave the cursor at offset zero. This is not a new query on ordinary paints or
a scrollback rebuild.
The origin is established on initial placement and refreshed with each valid frame.
Before entering an alternate-screen panel, the frontend restores the primary
cursor to that origin: DECSET 1049 saves the entry cursor into the primary
savepoint, so entering at the editor caret would overwrite the origin needed
when a resized panel closes. The panel's own caret never becomes the primary
frame's anchor. It also clears the replaceable primary frame before entering the
panel; otherwise a tiny resize of the hidden primary screen could move a status
bar into unreachable scrollback. On return the cached live frame is repainted,
or the whole transcript is rebuilt if primary-screen geometry changed in rebuild mode.
Until then, resize recovery must not restore an unrelated shell savepoint. A
draw or insertion that notices a resize must not overwrite it with stale
absolute coordinates afterward. Exit clears from the terminal-specific origin too.

Recovery and insertion do not reverse-scroll the transcript to align a shortened
frame with the bottom. Apart from depending on stale screen coordinates, Foot's
reverse scroll can back its grid into the scrollback ring and erase recent
history. The live origin stays attached to the terminal's existing transcript;
new output and relative reservations scroll upward only as needed.

Terminal input has one owned reader thread, and nothing else reads the
terminal concurrently. On Unix, while idle it sleeps in a level-triggered
`poll(2)` over the controlling terminal and a wake socket (fed by commands and
a `SIGWINCH` self-pipe) with no timeout: an idle frontend makes no wakeups, and
shutdown wakes and joins it at once. Once input or a resize is ready, it drains
events through `crossterm::event::poll`/`read` (configured with `use-dev-tty`
so level-triggered readiness is preserved and a simultaneous resize never
swallows a keystroke) with a 1 ms drain timeout only after readiness, and
reports terminal loss (`BrokenPipe`) if the terminal hangs up with no remaining
events.

Initial capability and cursor queries (`supports_keyboard_enhancement` and the
startup `cursor::position`) run before the reader thread starts. Subsequent
preserve-mode cursor queries during resize recovery pause the reader first and
await its acknowledgement between polls—so the worker has released crossterm's
global input lock rather than parking inside a poll—then recheck resize
readiness before querying `crossterm::cursor::position` and resume the reader
afterward. If a cursor query times out, further cursor queries are disabled for
that inline screen (`query_cursor`) so a late untagged reply can never be
mistaken for a new answer.

The frontend owns finished output until the terminal writer accepts it. Event
handling queues styled rows without painting. A draw prepares one frame plan:
a bounded history prefix, the replacement live rows, and the caret. The writer
receives that whole plan, never an instruction to repaint an old tail before
inserting new history. History acceptance and live-paint acceptance are separate:
a resize after insertion may reject the live paint without making the next draw
insert the same history again. Acceptance means a successful validated write,
not confirmation that the terminal has displayed it.

Unaccepted rows stay in the frontend, in order. Each offer wraps the original
styled rows at the current width; rejected offers do not replace those originals
with their temporary wrapping. A bounded offer may end within a long row: only
its accepted source prefix is retired. Markdown still determines stable rows via
`bruh-md`; this pending queue does not reinterpret its already-published Markdown
row boundaries. A separate source ledger owns full scrollback rebuilds. A successful
rebuild supersedes the whole pending queue, including rows not yet accepted by the
ordinary frame writer; a rejected rebuild retires nothing.

The existing event-driven frame budget applies to history as well as the live
area. Bursts combine into the latest complete frame; no token or history row is
dropped. Input and end-of-turn flushes bypass the budget. There is no idle redraw
loop. Viewport growth and paid shrinking are planned once per offered frame:
only the history in that offer can pay for giving held rows back.

A visible update includes live-region resizing, transcript insertion, and the
replacement live frame. Clearing/rebuilding the region is not a separate frame:
a table header or status bar must not blink out between those operations. After
Markdown rows become permanent, insertion uses the new live tail, never a cached
copy of the rows just committed. Synchronized output (DEC mode 2026) is a boolean
on the wire, not a nesting counter. Frontend guards may nest synchronously, but
only the outermost guard sends begin/end; no guard may cross an async suspension.
Tests inspect every externally presentable mutation, not just settled PTY reads,
and model the terminal's actual boolean synchronization semantics. The mock
provider can pace deltas with `delta_delay_ms` to exercise intermediate frames.

Inline terminal geometry is a snapshot, not something ratatui may change during
a paint. Encode each live paint, including cursor placement and the saved origin,
off-wire and recheck geometry before writing it; a resize during encoding must
discard the stale layout. Even a validated write must use relative positioning,
because consumption can follow a later resize. Ratatui's automatic horizontal-
shrink path, which clears finished conversation too, is never used. When the ioctl size differs, live writes and viewport
height changes wait; transcript rows queue in order until an explicit rebase.
During a continuous resize, inline recovery waits for 100 ms of unchanged
geometry and resize generation before querying, clearing or repainting. Repeated
clear/rebase cycles during a pointer grab race the terminal's own reflow and can
turn the last transcript row into live furniture or leave old spinners behind.
This is a nonblocking rendering gate: input, tools and model events continue;
transcript rows stay queued and the latest live frame replaces intermediate ones.
A same-size bounce restarts the quiet period too.
Exit drains queued output after recovery before releasing the inline screen.
Queued rows are fitted again to the placed viewport's width before insertion:
a row laid out before a shrink must not be clipped by a newer, narrower buffer.
Each insertion chunk, including clearing the old live frame, scrolling, drawing
and saving its new origin, is encoded off-wire. Geometry and generation are
checked before committing that entire chunk. A rejected chunk stays queued and
invalidates the cached placement; it must never scroll first, reject the rest
later, and report the transcript as successfully written.
The frontend checks geometry at model-step rendering boundaries, on every resize
event, and on a frame timer while a refit is pending (the quiet period, or a
retry after a query crossed a change). Every SIGWINCH reaches the idle loop as a
resize event, so an idle frontend with nothing pending arms no timer and makes
no wakeups. On Unix, an independent
SIGWINCH generation invalidates the frame even after a same-size bounce: the
intermediate grid may have destroyed cells, and resize event delivery can coalesce
intermediate sizes. A cursor report whose query
spanned a size or signal-generation change is discarded and queried again before
any writes. Placement acknowledges only the generation it actually measured.

A missing resize cursor report must not terminate a session. After a timeout,
the frontend keeps using its relative origin for clear-and-reserve recovery;
it does not replace a working anchor with guessed bottom-row coordinates.
Further cursor queries are disabled for that inline screen because a late
untagged reply could otherwise
be mistaken for a new answer. Leftover live rows remain possible if the terminal
has clipped the saved origin out of view and cannot report that fact;
a warning in the diagnostics panel explains the degradation, and input and the
durable conversation must remain usable.

Reasoning is deliberately *not* Markdown. Thinking text is half-written markup
by nature; rendering it would give it headings and code blocks it did not mean.
It stays dim, line by line, as before.

**`bruh-cli`**'s stdout renderer stays raw. It is the dumbest frontend by
design — it writes events to a stream in the order they arrive, and that stream
is usually a pipe. Markdown there would either buffer a block before showing
anything or need a cursor it does not own.

### Web charts

`bruh-web` renders fenced `chart` blocks as interactive charts. Their body is
strict JSON in Chart.js configuration format, as Chart.js accepts it. For
example:

````markdown
```chart
{
  "type": "line",
  "data": {
    "labels": ["Mon", "Tue", "Wed"],
    "datasets": [{ "label": "Temperature (°C)", "data": [18, 21, 19] }]
  },
  "options": { "plugins": { "title": { "display": true, "text": "Temperature" } } }
}
```
````

Supported types are `line`, `bar`, `pie`, `doughnut`, `scatter`, `bubble`,
`radar` and `polarArea`, including mixed datasets and time axes. A chart uses
local, inline data only: no JavaScript, callbacks, custom plugins, custom
parsing overrides or remote resources. The web session's root and child agents receive these format
instructions; terminal sessions do not. Charts remain ordinary Markdown
in the journal, message copying, exports and other frontends.

The renderer participates in the Markdown parser rather than splitting prose
with a regular expression. Ordinary code, inline code, nested fences and Mermaid
keep their existing meaning. An incomplete streaming chart shows a pending state,
not a parse error or a partially plotted series. Once complete, it renders the
same way in live output and restored history. Invalid or unsupported charts show
a local error and retain the source without breaking the rest of the transcript.
Chart inputs are bounded to 256 KiB, 20 datasets, 10,000 total points and 20 levels
of JSON nesting. Numbers must be finite; nonzero magnitudes must be between
`1e-100` and `1e100`, including numeric text the library can coerce.
Prototype-related and underscore-prefixed internal keys are rejected, including
resolver fallback controls.
Rendering-work controls are bounded too: at most 10 scales, tick/sample counts
from 1 to 1,000, tick precision from 0 to 20, positive tick steps (whole numbers
for time axes), numeric category limits within the label-index budget, and arc
angles/circumferences from 0 to 360 degrees. Automatic major ticks are disabled.
Scale types, axis directions/positions and time units use built-in allowlists.
Invalid controls are rejected before calling the
chart library so a small configuration cannot start an unbounded tick, option
resolution or drawing loop.

Charts fit the available message width in light and dark themes. Hover tooltips
and legends are interactive; a data table and JSON source remain available, and
the plotted chart can be downloaded as a PNG. Theme changes update mounted charts,
and leaving a chart releases its canvas and observers. Chart assets are bundled
locally and loaded only when needed, with no CDN or render-time network requests.

## Full-screen transcript search

In transcript focus (Tab), `/` starts a search. In the composer `/` is ordinary
text; `:find TEXT` runs the same search. Enter selects the first occurrence in
loaded, copyable text as displayed (expand a tool first to search its details).
Search is literal and case-sensitive. A match can cross a soft wrap, not a
logical line break. Both ends must be selectable cells; a space hidden by
wrapping can be inside a match but cannot be its first or last character.
Refreshing the transcript preserves a query being edited. With no transcript,
Find reports a miss and leaves the composer active.
`n` and `N` in transcript focus select the next and previous
matches, wrapping at either end. Esc leaves search without editing the draft or
interrupting the running turn.

## Diagnostics

Ctrl-W or `:diagnostics` opens a read-only, alternate-screen diagnostics panel
(full screen: a card, and Ctrl-W only in an empty composer, where it has no word
to delete; what follows holds for both).
Runtime notices, retry failures, request repairs, turn/action errors and frontend
configuration/save diagnostics go here, not into chat scrollback. Core notices
retain their source and are informational; retries and repairs are warnings,
turn/action/save failures are errors. Untyped frontend notifications, including
nonfatal startup diagnostics, are warnings. Explicit command output,
stop decisions, turn cancellation and failed tool results stay in the transcript.
An action the user asked for (resuming from Ctrl-S, `:cd`, `:name`, `:compact`,
a model or effort selection) that fails also shows the first line of its error as
command feedback below the status bar until the next key, so a refused request is
never silent; the full error stays in the panel. Likewise a failed turn writes
the first line of its first error into the transcript, directly above its
`failed` footer (clipped to 400 columns), so the footer never stands without a
reason.
Shutdown save failures remain visible on exit, when the panel is no longer
accessible. The plain stdout renderer is unchanged.

A compact status-bar badge shows a severity symbol and the retained count only
when there are diagnostics; it carries no shortcut hint. Unseen entries highlight
it by severity; opening the panel
acknowledges them without deleting them. The panel shows newest entries first,
with severity, source and full wrapped text. Arrow keys, PgUp/PgDn and Home/End
scroll; Esc, q or Ctrl-W closes it. Tiny terminals clip furniture, not message
storage. The most recent 200 entries are retained for this TUI process, including
across session switches; they are not journaled or sent to the model.

Opening or closing the panel preserves the draft and caret. Turns, task updates
and frontend notifications continue to be consumed while any panel is open;
diagnostics never paint over that panel. Only the failed-turn summary described
above enters the rebuilt chat transcript.

## Rebuilding native scrollback

The TUI owns wrapping, including list indentation, table sizing and user-message
continuations. Terminal soft wrapping is not a substitute for that layout.
`tui.resize-scrollback` defaults to `rebuild`; `preserve` keeps the previous
append-only resize behaviour. Configuration changes apply to subsequent resizes.
`:redraw` and Ctrl-L explicitly request a rebuild in either mode, without
submitting a model prompt or running any core events again. Ctrl-L preserves the
draft and caret; `:redraw` consumes the command itself like other colon commands.

The placement/query rules above remain the preserve-mode fallback. In the default
rebuild mode, recovery after a width change instead resets to a known origin as
described below. Only the width decides wrapping: a settled resize that keeps the
width the frame was placed at but changes its height, such as an on-screen keyboard
opening, uses the preserve-mode recovery in either mode. Its rows are still laid
out correctly, and replacing them costs the whole ledger in bytes, which over a slow
link (SSH from a phone, through GNU screen) takes minutes. A same-size bounce still
rebuilds: the intermediate size was never observed and may have destroyed cells.

The frontend retains a **display transcript**, independently of the agent's
compacted request history. It contains startup context, user messages, Markdown,
reasoning, settled tool presentations, command output and usage lines in display
order. Runtime diagnostics live separately in the diagnostics panel. Conversation
turn numbering and the palette at emission time are retained with each item, so
replay restores user panels at the new width without advancing the live
conversation projector. Width-independent styled lines are retained
before wrapping; Markdown
retains source and source-based emission checkpoints, including ancestral list
context and reference definitions. Each emission is its own entry: a user
message, a tool call with its result, a usage line, a notice or command output.
Consecutive Markdown of one document, and one run of reasoning, coalesce into one
entry. Replaying an unfinished document emits
only its committed prefix; its mutable tail remains in the live frame. A replay
never advances those checkpoints or repeats model/tool lifecycle events.

`tui.scrollback-items` (default 30; 0 is unlimited) bounds how much of the ledger
one write puts into native scrollback. A resize rebuild, a return from a child
agent's view, and the history projected when a session is resumed or switched write only the newest that many entries, after one dim marker line
counting the earlier entries left out. The cost of a rebuild is then independent of
the conversation's length. Left-out entries stay in the ledger and the session;
Ctrl-L and `:redraw` replay the entire ledger once. A changed bound applies to the
next such write.

Restoring history is bounded the same way. A resume, a switch or a remote
replacement lays out only enough of the newest items to fill that bound — cut
where no tool call waits for its result, widened until the bound is met — and
keeps everything before as one deferred ledger entry: its items, unprojected,
with the turn number they end at. Laying a conversation out (Markdown,
highlighted commands, diffs) is most of what restoring it costs, and most of it
is never written. A write that reaches back that far (Ctrl-L, or a bound of 0)
projects the deferred items as they would have been, from their own start. Their
tool outputs join the outputs list when it is first opened. History still being
loaded holds its place as a counted entry until it arrives, then becomes
deferred; with a bound of 0 its arrival rewrites everything. A tool result's
preview reads only the lines and columns it shows, however long the output.

After the existing resize quiet period, rebuild mode renders this ledger at the
settled width and replaces native scrollback and the live frame together. Live
furniture a height change left behind where preserve recovery could not locate
it is repaired by Ctrl-L. Pending old-width rows are superseded by the ledger, not appended after it. The
entire replacement is encoded off-wire, checked against current geometry and
resize generation, then written under synchronized output. A rejected replacement
leaves pending output and the rebuild request intact for retry. There is no
cursor-position query: a full reset establishes a known origin independently of
the old terminal's reflow. The new live frame is bottom-pinned, with its saved
origin, real draft caret and terminal modes restored. Panel resizes are rebuilt
only after returning to the primary screen.

Reset order is home, erase display (ED2), then erase scrollback (ED3): terminals
which archive a cleared display must not preserve a second copy. This intentionally
clears **all native scrollback**, including shell output preceding bruh, and can
reset the user's scroll position. `preserve` is the non-destructive opt-out. No
alternate-screen scrollback UI is introduced, and ordinary frames never clear
history. The transcript remains available after exiting.

## Tests

- `crates/md/src/*.rs` — the renderer, the wrapper, the sealing rules and the
  optimism, each asserted on directly. `sketch()` writes rows with their styles,
  so one `assert_eq!` covers text *and* colour; a renderer that lost all its
  colour cannot pass.
- `crates/md/tests/invariant.rs` — the property, four ways: a corpus of
  documents chosen to break things, every chunking of it (1, 2, 3, 5, 7, 13, 64
  characters, by word, by line, whole, and pseudo-random) at four widths;
  400 documents grown from a grammar, byte by byte; 400 strings of Markdown
  punctuation soup; and the same at widths of 1, 2, 3, 6 and 17 columns. Every
  document is also run with `\r\n` and with `\r` line endings, and every one of
  them checks the prefix property at *every* step, not just at the end. All of
  these found real bugs. The nested release-notes document
  (`crates/md/tests/fixtures/nested-release-notes.md`) is a fixture with inner-block
  emission checkpoints across chunk sizes, widths and LF/CRLF. List coverage
  also includes 784 combinations of body shapes, all two-way splits and every
  possible EOF of adversarial examples. Every delta checks styled permanent
  prefixes and the complete optimistic live view, not only the finished output.
- `crates/md/tests/replay.rs` — checkpoint intervals agree with original emissions
  and with full replay across widths and chunk sizes; open lists/fences retain
  their source frontier and late reference definitions keep their original scope.
- `crates/tui/src/lib.rs` — the event pipeline against a recording `Screen`:
  styles reach the transcript, a fence streams line by line, completed numbered
  findings do not disappear as the next item arrives, the live region crops and
  lands in full, nothing is drawn twice, resumed history matches what streamed,
  and a streaming table commits completed rows without collapsing them. The release-notes fixture
  checks that once a bullet appears it never disappears from the combined live
  view and scrollback, and that completion agrees with a one-shot styled render.
  Ledger rebuilds also preserve styles, interleaved notices, reasoning hard breaks,
  draft input and non-message decorations, without repeating accounting.
- `crates/cli/tests/render.rs` — the real binary on a real pty, asserting on the
  terminal's grid: a heading is bold and magenta at the cell, fenced Rust is
  syntax-coloured at the keyword and indented, `**` never reaches a cell, each fence line appears before the fence
  closes and exactly once, a table longer than the live region streams its rows
  in order without collapse and rebuilds cleanly during resize, the release-notes fixture's full row sequence reaches the terminal exactly once at
  two sizes, and the prompt still sits at the bottom while the region grows. The
  pinning rule has its own set: recalling a multi-line message from history and
  going back to the draft, cycling a history of unequal heights, clearing a
  pasted paragraph and letting a turn pay the rows off one line at a time,
  opening a colon command from a wrapped prompt, resizing while rows are held,
  and the same on a screen with eight rows. Resize regressions also stop the
  child to coalesce input and signals, hold terminal replies across another
  size change, withhold or deliver replies late, shrink a streaming transcript,
  and run seeded multi-resize/paste bursts while checking that no live prompt
  becomes transcript. Default rebuild restores clipped tables and wide rows,
  preserves the actual draft caret, replaces pre-bruh history, and permits later
  turns. Explicit redraw leaves the journal unchanged; preserve mode retains the
  cursor-query regression coverage. Paced table tests inspect every presentable mutation at
  three terminal sizes, including updates between PTY reads: a header must never
  blink out or duplicate, and exactly one status bar stays on the penultimate row.
  Each shortcut panel also cycles through tiny and wide resizes with a preserved
  draft and durable history.
- `crates/cli/tests/real_terminal.{rs,py}` — opt-in Linux regressions in real
  Kitty and Foot on private headless Sway compositors, with temporary
  configuration and no network. A Foot hyperlink case binds Ctrl-I to URL mode
  and captures launches with a private opener: a long OAuth destination must
  arrive intact from resumed and streamed Markdown, after a shrink and Ctrl-L,
  without printing the raw destination after its label.
  Twenty ordinary resizes, alternating live and
  stopped frontend, must keep every nested-list marker, wrapped continuation
  token and draft word exactly once; widening must restore wide physical history
  rows, not merely retain cells in their old narrow layout. Another 24 extreme resizes exercise
  independent caret reflow at 10–20 columns: the editor may crop a tall draft,
  but must never strand copies and must restore the whole draft when widened.
  Separate cases resize all three panels repeatedly and stream a 70-row table
  across twelve resizes and a subsequent turn, checking the entire terminal
  history for duplicate headers, rows, prompts and status bars. Fixtures use the
  current journal codec. `BRUH_TERMINAL_SCREENSHOTS=/tmp/panels` optionally captures
  each panel on the private compositor (requires grim).
  Run with
  `cargo test -p bruh-cli --test real_terminal -- --ignored --nocapture`;
  Python 3, Kitty, Foot, wtype, Sway and software EGL must be installed. These
  catch reflow and scrollback behaviour that the small PTY emulator cannot model
  fully. Foot tool-completion cases stream long code rows, hold two real bash
  calls behind file gates, complete them in reverse order, and check native
  scrollback for stranded spinners, prompts, status bars and lost code markers,
  including after a subsequent turn. One case never resizes. Two others use
  `virtual_pointer.c` and a held Super key to right-drag a floating window through
  six 100-motion bursts, releasing a tool while a drag is in progress. Both
  Foot's default resize debounce and `resize-delay-ms=0` are exercised. Window
  geometry must actually change; sending cursor commands that never resize is
  not a passing test. Geometry traces record both window pixels and ioctl
  columns, which can lag during interactive resize. These drag cases additionally
  require a C compiler and libwayland-client development headers. Failed runs
  retain per-burst captures and geometry traces in the reported temporary
  directory. Run them with
  `cargo test -p bruh-cli --test real_terminal foot_ -- --ignored --nocapture`.
  Another deterministic PTY regression withholds output consumption, queues a
  running tool and a completed answer against the old size, reflows the emulator,
  and only then applies those bytes while the application is stopped. No
  corrective repaint can hide an old footer or lost output; the old binary
  fails with three `WAITING` bars and truncated text. Styled-row encoding also
  tests wide glyphs and verifies that its only remaining escapes are SGR and
  validated OSC 8 hyperlinks.
  Kitty regressions similarly queue an editor growth or completed answer before
  moving the live tail relative to the cursor, explicitly leaving DECSC behind.
  They check output before recovery can hide stale absolute paints or an incorrect
  post-insertion cursor offset, then check it again after publishing the new size.
  Recovery itself is also delayed in the PTY after its cursor query succeeds,
  then applied after a second reflow or height change. Both relative transports
  must preserve every history marker and exactly one draft/status before and
  after the next recovery and a subsequent turn. A missing query reply and a
  late reply on a later resize must not discard their relative origin either.
  Seeded real-terminal stress cases cross the 100 ms recovery quiet period with
  960 size changes, checking all 2,400 transcript word markers and one empty
  prompt/status after every burst. Foot runs with and without resize debounce,
  and with `TERM=xterm-256color` to cover the generic transport. Kitty runs the
  same profile. `BRUH_TERMINAL_STRESS_SEED` and
  `BRUH_TERMINAL_STRESS_ROUNDS` extend the run; failed runs retain the generated
  geometry/delay sequence with their terminal capture.
  A deterministic PTY regression also feeds keys and completes a model response
  during a resize burst: no cursor query may interrupt that burst, and all queued
  content must appear once after it settles. Unit tests exercise quiet-period
  resets and rejected output batches without sleeping or writing to a terminal.
  A deterministic PTY regression also models Foot's scrollback ring,
  covering both resize recovery and insertion after a live-frame shrink.
  Height-only regressions grow and clear a multi-line draft, then shrink below
  the held frame height without changing columns. The PTY models Foot's
  bottom-clamped saved origin; isolated Foot and Kitty runs exercise repeated
  shrink/grow cycles both with the application stopped and live. They check
  the entire native history for exactly one status bar and prompt, preserve
  every transcript marker, and repeat the check after a subsequent turn.
