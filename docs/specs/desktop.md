# Desktop

Driving this machine's desktop. One tool, `desktop`, implemented in
`crates/desktop`: see what windows exist, look at one, click in it, type into
it.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## The vocabulary is theirs; the model is ours

**implemented.** The action names are the ones Anthropic's `computer` toolset and
OpenAI's `computer` tool already use — `screenshot`, `left_click`, `double_click`,
`left_click_drag`, `mouse_move`, `left_mouse_down`/`up`, `scroll`, `type`, `key`,
`hold_key`, `cursor_position`, `wait` — and where the two vendors disagree, the
other spelling is an alias. So is the parameter shape: `coordinate: [x, y]`,
`start_coordinate`, `path`, `scroll_direction`, `scroll_amount`, `duration` in
seconds, `keys` as either `"ctrl+c"` or `["ctrl", "c"]`, and a chord arriving in
`text` for `key`. A call written for either tool arrives here meaning what it
said, and there are unit tests naming every member of both surfaces plus a live
test that puts `{"action": "left_click", "coordinate": [x, y]}` through the whole
chain and asks the page where it landed.

This is not politeness. A model has seen those names orders of magnitude more
often than any we could invent, and a name it has to be taught from a tool
description is a name it gets wrong when the task gets hard.

What is **added** to that vocabulary is the part neither vendor has: a desktop
made of windows. Both vendor tools take a screen and a coordinate. That is the
design this one rejects, for the measured reason below — so `windows`, `outputs`,
`focus` and `zoom` have no vendor counterpart, and the coordinate space is a
window's image rather than the screen.

| | vendor `computer` tools | here |
|---|---|---|
| unit | the screen | a window |
| coordinate space | screen pixels | the image the last screenshot returned, mapping stated |
| a stale coordinate | clicks whatever is there | refused, with what changed |
| capability gaps | not expressed | the action fails saying what is missing and why |

---

## Screenshot before click

**implemented.** `x`/`y` on a pointer action are **coordinates in the image a
`screenshot` returned** — click what you saw, with no arithmetic. The tool converts
through the mapping it recorded for that window, and refuses when it cannot do
so honestly:

| refusal | why it exists |
|---|---|
| no screenshot of this window yet | the coordinates would be in a space nobody defined |
| the window moved or resized since | the mapping describes a window that is no longer there |
| the point is outside the image | an index into a picture that has no such pixel |
| the point is outside the window | a coordinate that is not the window's to give |
| another window is on top there | the compositor's own answer, and the failure that started all this |

`screen_x`/`screen_y` take raw logical screen coordinates for when the image is
not where the position came from.

The last refusal is the desktop's `elementFromPoint`: sway's tree is asked which
visible window owns the resolved point, and a click is refused if the answer is
not the window that was named. Without it, a click aimed at a window's
remembered rectangle lands in whatever is showing there — which is exactly how
this began.

---

## Zoom, and what x/y means afterwards

**implemented.** A window scaled to fit 1280 on its longest edge can be
illegible — a 3840-wide output is downscaled threefold. `zoom` takes a `region`
in the window's captured image and returns that part at full size.

**After a zoom, `x`/`y` refer to the zoomed image**, and the result says so.
Anthropic's computer tool keeps coordinates in the full screenshot's space after
a zoom, to avoid confusing the model. This goes the other way because clicking
precisely is *why* anyone zooms, and because every capture here states its own
mapping — so the space is never implicit. `screenshot` the window again to get the
whole of it back.

That distinction is also where a real bug lived: the staleness check compared the
mapping's own area against the window's rectangle, which is true only for
full-window captures, so **every zoom looked stale and every click after one was
refused**. Each look now records the window's rectangle *at the time* alongside
its mapping, and the check compares that. The live test found it within a minute
of the zoom existing.

---

## Dragging does not work here, and says so

**measured, not built.** While a button is held the compositor has an implicit
pointer grab, and synthetic movement through `swaymsg seat … cursor` is not
delivered inside it — neither `set` nor `move`. The application receives the
press and the release at the same point with no motion between them, which is
two clicks and not a drag. The same commands move the pointer perfectly with no
button held, which is why clicking works.

So the action exists, refuses, and explains — including what would fix it: a
virtual pointer device (the `wlr-virtual-pointer` protocol in-process, or
`ydotool` with access to `/dev/uinput`), because those generate real pointer
events rather than asking the compositor to move its own cursor. The press and
release halves are already separate in the backend for exactly that successor.

---

## Typing follows focus, not coordinates

**implemented.** Keystrokes go wherever the keyboard is pointed, so `type` and
`key` check *focus* rather than geometry, and refuse by naming what would have
received the text instead:

```
foot "…" is not focused, so this would type into firefox "…" — pass
`focus: true` to focus it first
```

Typing needs `wtype`, because sway's IPC can move a pointer and press buttons
and has no command that means "type this string". When it is absent, `type`,
`key` and `hold_key` refuse and say what would enable them — the description
does not change, for the reasons under Backends below.

**`wtype` is verified against a real application, not against its own argument
vector.** `keys.rs` had twelve unit tests of the argv — matched modifier pairs,
repeats in one call, text never in argv — and every one of them passed while
typing on this machine did not work at all, because none of them ran `wtype`.
`tests/keys.rs` types into a Firefox opened for the purpose and asks the page
what arrived: text, 400 characters of it, twenty named keys, six chords with
their modifiers, `repeat`, `hold_ms`, and that nothing is left held afterwards.

Four things that suite established, none of which were guessable:

- **A held modifier cannot be combined with typed text.** `wtype` sets the
  modifier state per character while typing, so `-M ctrl - -m ctrl` with `a` on
  stdin delivers a plain `a` with ctrl reported as *not held*. A chord therefore
  presses its key by name; only an unmodified character goes through stdin,
  where the path is proven for accents, CJK and emoji.
- **A character is not its own keysym name.** libxkbcommon resolves `a`, `A` and
  `1` as themselves and answers NoSymbol for `+`, `-` and `/`. The Unicode form
  `U002B` resolves for all of them, so every character in a chord is named that
  way. `U+002B` does *not* resolve — the plus is not part of the format.
- **`wtype` will not apply a held shift.** Its keymap has one level per keycode,
  so pressing `k` with shift down delivers `k`. `shift+a` would produce a
  lowercase `a`, so the shift is applied to the character here — for letters
  only, because shift+1 is layout-dependent and guessing is worse than leaving
  it.
- **`event.code` is meaningless under `wtype`.** It reuses a scratch keycode, so
  a page receiving `ctrl+shift+k` reports `code: "Escape"`. Applications that
  match a shortcut on the physical key rather than the character may not see it.
  Nothing here can fix that; it is a property of injecting through a synthetic
  keymap.

And one that is about `wtype` rather than about keys: **it exits 0 when it did
nothing.** `wtype -Z` prints "Missing argument to -Z" on stderr and exits zero,
so an unrecognised option or an unresolvable key name is reported only there.
The runner treats any stderr output as failure, because trusting the status
makes a silent no-op look like a successful keystroke — the worst available
failure, since the model believes it typed and acts on that.

`wtype` is detected by looking for it on PATH rather than running it. `wtype -h`
would be the obvious probe and is worthless given the exit-code behaviour above,
and starting an input tool during startup detection is a poor idea on somebody's
desktop.

While it has not been found, the PATH lookup is repeated each time typing is
asked for, so installing `wtype` takes effect in a running session; once found,
the answer is kept. The refusal is the whole remedy, not just the gap: it names
the program and the package commands that install it (`pacman -S wtype`,
`apt install wtype`) and says no restart is needed. Measured failure that led
here (2026-09-26): with `wtype` absent the tool answered only "this desktop cannot
type" — the backend never overrode the generic reason, and its own actionable
message sat behind the same check, unreachable — and after `wtype` was installed
it kept refusing until restart, because the probe ran once at startup.

A chord is one key with modifiers held around it, released in reverse. Names are
the ones a browser taught the model — `Enter`, `ArrowUp`, `PageDown` — mapped to
the X11 keysyms `wtype` wants (`Return`, `Up`, `Next`), because three
vocabularies meet here and only one of them is the model's. `repeat` presses a
chord up to 50 times in one call, and `hold_ms` holds it down, using the `-s`
delay `wtype` documents for the purpose.

**Text goes through stdin, never argv.** `wtype` has no `--` to end its flags, so
a string beginning with a dash would be read as one; `-` as an argument means
"read stdin here", which is documented and unambiguous. A single character in a
chord takes the same route for the same reason.

---

## Why seeing came first

**implemented.** [RFC 0006](../rfcs/0006-computer-use.md) measured a desktop
before proposing anything, and one measurement decided the shape:

> A click aimed at a window's remembered rectangle landed in a terminal, because
> the window was on a workspace that was not showing on that output.

A screen coordinate does not belong to a window. It belongs to whatever is
visible there *now*, and a window on a hidden workspace cannot be clicked at
all. So the first half of computer use is making that legible — which windows
exist, which can be seen, and what one looks like — and the input half comes
after, on top of a coordinate story that has been shown to work.

That story is now shown to work twice over. A model read a window captured at
1054x1280 for a 1150x1396 rect and located the image's centre at (2975, 732) —
the window's own centre, to the pixel. And the input test proves the same
arithmetic against an independent witness: **moving 200 image pixels moved the
click 218 logical pixels in the application, exactly the 1.091 the mapping
claimed.**

Three facts that only measurement produced:

- **A Wayland client cannot know where it is on screen.** Firefox reported
  `mozInnerScreenX` of 660 for a window sway places at x=2400. The application
  can never be the source of geometry; only the compositor can. Any design that
  asks the app where it is is broken on Wayland.
- **A press in the same instant as the move is not delivered.** The compositor
  agreed the point belonged to the window, and the window received nothing,
  because the surface had not yet had its enter event. There is a 60ms wait
  between moving and pressing for that reason, and a real click has a duration
  rather than being a zero-length press.
- **CSS pixels are logical pixels, 1:1.** The scale lives entirely between the
  image and the screen; the application never sees it.

---

## Logical coordinates, and a mapping that is measured

**implemented.** Everything the tool reports is in the compositor's *logical*
space, because that is the space input happens in. Pixels are a different
number, and on a desktop with a laptop panel and an external monitor they
differ per output (a representative layout):

| | pixels from `grim` | logical rect |
|---|---|---|
| eDP-1 | 2560x1600 | 1280x800 (scale 2.0) |
| DP-1 | 3840x2160 | 3840x2160 (scale 1.0) |

In a browser we pin `devicePixelRatio: 1` and the screenshot *becomes* the
coordinate space. A compositor will not take that instruction, so instead:

- capture at `grim -s <f>`, which does give logical-sized pixels at `-s 1`,
  choosing `f` so the longest edge fits 1280 — never above 1, because upscaling
  invents detail and doubles the tokens. That is also under 2000, the smallest
  edge any provider may fit images to ([core tools](core-tools.md#images)), so
  fitting can re-encode a capture but never rescale it out from under its
  mapping;
- then **measure the image that came back** and derive the mapping from it.

The second half is not fussiness. Asked for a 1536x1396 window at scale 0.833,
`grim` returned 944 pixels of height where multiplying and rounding said 945. A
mapping that disagrees with the image by one pixel is a mapping every coordinate
is read through, so the prediction is thrown away and the PNG header is the
truth. Factors are per axis, and both are stated when they differ:

```
image 1054x1280 covers logical 1150x1396 at 2400,34 — image x 1.091 + (2400, 34) = screen
image 800x600 is the logical size — image + (100, 50) = screen
```

---

## A window is the unit

**implemented.** `windows` lists every window with the compositor's id, its
application, output, workspace, logical rect, and whether it is focused,
visible, or hidden. Visible ones are listed first.

`screenshot` takes `window` — an id, or text matching a title or application. A
match that names several windows is **refused with the candidates** rather than
resolved by taking the first, unless exactly one of them is visible; acting on
the wrong window is the failure this tool exists to prevent.

**A window that is not showing is refused, not focused.**

```
foot "…" is on DP-1 workspace 3, which is not showing — nothing is there to
photograph. Use `focus` first if that is what you want.
```

Focusing it silently would rearrange the user's desktop; capturing anyway would
photograph a different window and label it this one. `focus` exists as its own
action for that reason, and says what it did.

---

## Privacy is a design input, not a footnote

**implemented.** A browser photographs pages it was told to visit. This
photographs whatever someone is doing — mail, chat, another terminal.

- **A window is the default; a whole output has to be named.** `screenshot` with
  `output` says in its own description that it takes in more than the task needs.
- **Captures are swept** after a week, the same as the browser's, and it matters
  more here.
- **Identical pixels are described, not sent again.** Two looks at an unchanged
  desktop cost one image and a sentence. And past about twenty images in a
  session the result says so, because that is where the per-image limits tighten
  — the same budget Anthropic's own guidance names.
- **Titles are treated as content.** The test fixtures are hand-written rather
  than recorded, because a real `get_tree` contains every window title on the
  desktop — chat threads, mail subjects, document names — and that is not
  something to commit to a repository. The live test declines to print the title
  of the window it refused, for the same reason.

---

## Backends

**implemented** for wlroots; the rest is where the seam is.

| | wlroots (sway, hyprland, river) | X11 | GNOME / KDE |
|---|---|---|---|
| status | **implemented** | **implemented** | intended |
| windows | sway IPC `get_tree` | `xdotool search --onlyvisible` | Shell D-Bus / KWin script |
| outputs | sway IPC `get_outputs` | `xrandr --query` | portal |
| screenshot | `grim` (wlr-screencopy) | ImageMagick `import` | portal ScreenCast + PipeWire |
| click, scroll | sway IPC `cursor` | `xdotool click` | — |
| typing | `wtype` | `xdotool type` | — |
| drag | **no** — pointer grab | yes | — |
| pointer position | **no** — IPC does not say | `xdotool getmouselocation` | — |

The two "no" rows are the reason capabilities live on the backend trait rather
than in the tool description. They are not missing work; they are things this
compositor's IPC cannot express, and X11 can. The tool advertises the same
surface either way and refuses at the moment of asking, with the reason:

```
this desktop cannot drag: while a button is held the compositor has an implicit
pointer grab, and movement asked for through sway's IPC is not delivered inside
it — the application would see a press and a release at the same point. It needs
a virtual pointer device (the wlr-virtual-pointer protocol, or ydotool with
access to /dev/uinput). Clicking, scrolling and typing are unaffected.
```

A description that varied per machine would also vary the cached prompt prefix
and make a benchmark number incomparable between environments — which is
presumably why Anthropic ships all seventeen computer members everywhere and
OpenAI removed the field that told the model what environment it was in.

The X11 backend exists because half the world still runs X and because the
benchmark guests do: an OSWorld image is an Ubuntu desktop on `:0`, and a tool
that only speaks to sway cannot be measured against anybody.

It is **tested against a real X server**, not only parsed. This machine is
Wayland and has no `xdotool`, so `crates/desktop/tests/x11.sh` builds the test
on the host and runs it in a container with Xvfb, openbox and `xev` — a real
session with a real managed window. `xev` is the oracle: it prints every event
the X server delivered, with the coordinates it arrived at. Measured there:

```
the pointer went to the stated screen point: (282, 250)
xev received the click at screen (282, 250), (201, 170) inside its own window
dragged from (182, 200) to (382, 300) with 13 motion events
xev received exactly the two characters, in order: ["h", "i"]
```

Three things that assertion catches which a weaker one would not. The click is
checked against xev's **absolute** coordinates, because its window-relative pair
is 20px off — openbox's title bar, not an error, and comparing the wrong pair
would have looked like a bug for the rest of time. The drag counts motion events
between the press and the release, because a press and a release at one point is
exactly what a broken drag looks like. And typing asserts the keysym *sequence*
rather than a count, because a count of four passes on text that was typed
twice — which is what happened the first time the test ran, and it was the
test's fault.

Two X-specific decisions worth knowing about:

- **`window_at` does not move the pointer.** The obvious xdotool answer is to
  move the pointer to the point and ask what it is over. That perturbs the state
  the caller is about to act on, and races anything else moving the pointer.
  `_NET_CLIENT_LIST_STACKING` plus geometry answers the same question without
  touching anything.
- **A window the stacking list does not mention loses to one it does.** Menus
  and tooltips are override-redirect and genuinely on top, so ranking them low
  can miss one covering the point. Ranking them high is worse: the
  desktop-background window is also unmanaged and spans a whole output, and if
  it won, every point would resolve to it and every click would be refused as
  covered. A missed transient beats a tool that refuses everything.

`swaymsg` and `grim` are subprocesses on purpose: they are what someone on this
desktop already has, they need no permission dialog and no daemon, and the
protocols underneath them are the same ones an in-process Wayland client would
speak. When that client exists it replaces one file and nothing above notices.

Detection checks **both halves** — the IPC answers *and* `grim` runs — because
half a backend is worse than none: a tool that could list windows and not
photograph them would be advertised as able to do both. With no backend the tool
is not offered at all, the bargain `bash` makes with `sudo` and `browser` makes
with Firefox. `--no-desktop` declines it on a session that does support it.
A daemon detects once and gives each terminal conversation its own fork of the
found desktop; a failed detection is not remembered, so a desktop that appears
later is found by the next conversation.

---

## Testing

**implemented.** The tree walking, the mapping arithmetic and the PNG header
reading are pure functions with no compositor in them, tested against a
hand-written sway tree that reproduces the shapes that matter: nested split
containers, a Wayland window and an XWayland one (`app_id` versus
`window_properties.class`), a visible workspace and a hidden one, an inactive
output, and a tree of junk that must yield no windows rather than a panic.

Two live tests, both `#[ignore]`d — the suite must pass with no compositor, and
nothing in `cargo test` may photograph a screen or move a pointer unasked.

`live.rs` proves what unit tests cannot: that sway's idea of a window's
rectangle and `grim`'s idea of the same rectangle agree, on a machine whose
outputs have different scales. It asserts the image is exactly the size the
mapping claimed, which is how the off-by-one above was found.

`input.rs` clicks through this tool and asks **Firefox** where the click landed,
through `bruh-browser` and BiDi. Asking the desktop tool whether its own click
was right would be asking the accused; the page is a witness with no part in
aiming. It clicks two points and asserts the *difference* the page reports
equals the difference the mapping implies — which needs no knowledge of the
browser's chrome height, and which is what caught every wrong assumption above.
It also checks that a drag is refused with its reason, that a scroll arrives in
the right direction, that a zoom enlarges and that clicking in a zoom's space
lands where the zoom says, and that an unchanged desktop is described rather
than photographed twice.

Two things that test learned the hard way, and now handles: **the deltas are
derived from the image**, because where a window opens and how big it is depends
on the layout at the time; and **it re-captures and retries** when a click is
refused for the window having moved, because it runs on a desktop somebody else
is using. A window that moved mid-measurement is the tool being right, not the
test being unlucky.

```
cargo test -p bruh-desktop -- --ignored --nocapture
```

---

## Not built, deliberately

- **Drag.** The button press and release are separate calls in the backend
  precisely so it can exist, and a drag needs a movement path rather than two
  points to be worth having.
- **AT-SPI refs.** The accessibility bus runs on this machine with two clients,
  neither an application anyone works in — the bridges are opt-in per toolkit.
  So the desktop is pixels-first, the opposite of the browser, for the same
  reason: take the addressing that is actually there. Where a window does expose
  a tree, naming its elements is worth having.
- **A benchmark.** `bench/desktop`, in the shape of `bench/browser`: tasks in a
  real application, scored by the application's own state. Without that number,
  more backends are architecture for its own sake.
