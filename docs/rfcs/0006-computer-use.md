# RFC 0006 — Computer use, on a desktop that does not want to be automated

**Status:** research, and the recommendation at the bottom is now built — see
[`docs/specs/desktop.md`](../specs/desktop.md). One conclusion here is the
opposite of what this document set out to propose.

[`docs/specs/browser.md`](../specs/browser.md) drives a browser: one process we
own, one coordinate space we pin, a DOM that always exists. A desktop is none of
those things. This is what measuring one actually says.

Everything numbered below was measured on sway 1.11 under Wayland, not read
off a wiki. Output sizes are shown for a representative layout: a laptop panel
at scale 2 and one external 4K monitor.

---

## What the desktop is, measured

**Capture works, per output, at the output's own scale.**

| | pixels out | sway logical rect | ratio |
|---|---|---|---|
| `grim -o eDP-1` | 2560x1600 | 1280x800 | **2.0** |
| `grim -o DP-1` | 3840x2160 | 3840x2160 | 1.0 |
| `grim` (everything) | **10240x4320** | 5120x2160 | mixed |

Three things follow, and they are the whole coordinate design:

1. **The scale is per output and it is not ours to pin.** In a browser we set
   `devicePixelRatio: 1` and the screenshot became the coordinate space. A
   compositor will not take that instruction. The same `grim` on the same
   machine hands back 2:1 on one output and 1:1 on the next.
2. **The whole desktop is not a capturable thing.** 10240x4320 is past every
   provider's image limit, would cost more tokens than the task, and spans
   physical screens no human looks at simultaneously.
3. **So the unit of work is one output, or better, one window** — and every image
   carries the factor that maps its pixels back to the space clicks happen in.

**Input works, and it is Sway's IPC.**

```
swaymsg seat seat0 cursor set 4480 720      # ok
swaymsg seat seat0 cursor press button1     # ok
swaymsg seat seat0 cursor release button1   # ok
```

Verified by clicking and watching an application react. No permission dialog, no
daemon, no extra dependency — and no portability beyond Sway.

**Nothing else for input is installed.** `wtype` (virtual-keyboard),
`wlrctl` (virtual-pointer), `ydotool` (uinput) are all packaged and all absent.
`/dev/uinput` is `crw------- root root`, so the uinput path needs a udev rule or
a group before it is a path at all. The portals are running, so libei via
`org.freedesktop.portal.RemoteDesktop` exists — behind a permission dialog.

**And the thing that actually bites:**

> The click above landed in a terminal.

The window it was aimed at was on a workspace that was not visible on that
output. A screen coordinate does not belong to a window; it belongs to whatever
is visible there *now*. A window on a hidden workspace cannot be clicked at all,
and clicking its remembered rectangle hits whatever took its place.

That is the desktop's version of the overlay problem, and it is worse: in a page,
`elementFromPoint` tells us what is on top. On a desktop, nothing tells us
unless we ask the compositor first.

---

## The conclusion that inverted

The browser tool went refs-first because a DOM is always there. The plan here was
the same shape: AT-SPI2 is the desktop accessibility tree, `read_screen` lists
elements, clicks address them.

**AT-SPI is running and almost nothing is on it.**

```
org.a11y.Bus                    -> unix:/run/user/1000/at-spi/bus_1
org.a11y.atspi.Registry         -> at-spi2-registry, pid 7955
clients attached                -> xdg-desktop-portal, swaync
```

Two clients, neither of them an application anyone is working in. No terminal, no
Firefox, no editor. Because the bridges are opt-in: GTK3 needs the at-spi2-atk
bridge, Qt needs `QT_LINUX_ACCESSIBILITY_ALWAYS_ON`, Firefox enables
accessibility lazily and only when it detects an assistive technology asking.
A tool can set those for applications it launches itself; it cannot retrofit them
onto the ones already running, which are the ones the user cares about.

**So: pixels first on the desktop, refs opportunistically.** The exact opposite
of the browser, for the exact same reason — take the addressing that is actually
there. Where AT-SPI *is* live, a `read_window` that names elements is worth
having, and it should say plainly when a window exposes nothing rather than
implying the window is empty.

---

## Shape

One tool, `desktop`, with the same bargain the others make: **advertised only
when a backend is found**, the way `bash` advertises `sudo` only when the
frontend supplied elevation, and `browser` only when a Firefox exists.

```rust
trait Capture { async fn output(&self, name: &str) -> Result<Shot>;
                async fn window(&self, id: WindowId) -> Result<Shot>; }
trait Input   { async fn move_to(&self, at: Logical) -> Result<()>;
                async fn button(&self, b: Button, down: bool) -> Result<()>;
                async fn key(&self, chord: &Chord) -> Result<()>;
                async fn type_text(&self, text: &str) -> Result<()>; }
trait Windows { async fn list(&self) -> Result<Vec<Window>>;
                async fn at(&self, point: Logical) -> Result<Option<Window>>; }
```

Backends, in the order they would be tried:

| | wlroots (sway, hyprland, river) | GNOME / KDE | X11 |
|---|---|---|---|
| capture | `grim` (wlr-screencopy) | portal ScreenCast + PipeWire | `XGetImage` |
| input | sway IPC, else virtual-pointer + virtual-keyboard | portal RemoteDesktop + libei | XTEST |
| windows | sway IPC `get_tree` | Shell D-Bus / KWin script | `_NET_CLIENT_LIST` |

`grim` and `swaymsg` are subprocesses, which is in this repo's character and
needs no dependency; the in-process wlroots path (`zwlr_screencopy_v1`,
`zwlr_virtual_pointer_v1`, `zwp_virtual_keyboard_v1`) is the same protocols
without the fork, and can replace them later without the tool noticing.

---

## The decisions that matter

**Act on a window, not on the screen.** `windows` lists what is open — title,
app id, output, workspace, rect, visible — and a click names one. A rectangle
without a window is a click into whatever is there, which is how the click in the
measurement above ended up in a terminal.

**Refuse to click a window that is not visible, and say why.** *"`Slack` is on
workspace 4, which is not showing on DP-1 — focus it first, or pass
`focus: true`."* A tool that silently focuses windows rearranges the user's
desktop; a tool that silently clicks anyway is worse.

**Report which window owns the point, before acting.** The compositor's tree
answers it, so a click into the wrong window is visible in the result the way
`clicked (412, 318) — on div#veil` is in the browser. Same sentence, same
reason.

**One coordinate space per call, and the factor travels with the image.** The
image is delivered at a stated size; model coordinates multiply back through
`logical / image`. Never the whole desktop, never mixed scales in one frame.
On a 3840-wide output the image is downscaled — which means the tool states the
mapping instead of pretending pixels are logical, because on eDP-1 they are
half.

**Typing is the weak link, not clicking.** Sway IPC has no "type this string".
The honest options are `wtype`, an in-process virtual keyboard (upload an xkb
keymap containing the characters, press them, done — what wtype does), or
uinput. Until one exists the tool should advertise no typing rather than fake it
by synthesising per-key IPC that cannot express arbitrary text.

**A screenshot of a desktop is a screenshot of someone's private life.** The
browser tool photographs pages it navigated to. This photographs Slack, mail,
whatever is on the other output. Per-window capture is the default for that
reason as much as for tokens, whole-output capture should be explicit, and the
screenshots-on-disk sweep matters more here than it did there.

---

## What this is worth

Unclear, and worth saying so. `browser` covers the tasks people actually ask an
agent to do on a desktop — a page, a form, a login. `desktop` adds native
applications, and on this machine the honest list of what it would enable is
short: an editor, a terminal (which `bash` already drives better), Slack, a
VM viewer. Against that: three backends, a permissions story, a privacy story,
and a coordinate problem the browser did not have.

The strongest argument for building it is not features but reach — it is the
only way to drive something with no API and no DOM. The strongest argument
against is that every such thing is a screenshot and a guess, and this document's
own measurement shows the guess landing in the wrong window.

**Recommendation** (done): build the *window* half first — list, find, focus, capture,
one output at a time, no input at all. It is a day's work, it is useful on its
own (an agent that can see a window is an agent that can debug a GUI), and it
answers the question the coordinate design turns on: whether a model given a
downscaled window image and a stated mapping clicks accurately enough to be
worth the rest.

Benchmark before backends: `bench/desktop`, in the shape of `bench/browser` —
tasks in a real application, scored by the application's own state. Without that
number, the rest is architecture for its own sake.

---

## Addendum: staying close to the vendor toolsets

**Decided, implemented.** The action names are the ones Anthropic's `computer`
toolset and OpenAI's `computer` tool already use, with each vendor's spelling for
the same action accepted as an alias, and the parameter shapes too —
`coordinate: [x, y]`, `start_coordinate`, `path`, `scroll_direction`, `duration`
in seconds, a `keys` list, a chord arriving in `text`.

The reason is not compatibility for its own sake. It is that a model has seen
`left_click` and `screenshot` orders of magnitude more often than any name we
could invent, and a name it has to learn from a tool description is a name it
gets wrong once the task is hard and the context is long. The vocabulary is free
to take, and taking it removes a whole class of failure that would otherwise be
indistinguishable from the model being bad at desktops.

What we do **not** copy is the model of the world. Both vendor tools take a
screen and a coordinate; this document's opening measurement is what that costs.
So `windows`, `outputs`, `focus` and `zoom` have no vendor counterpart, the
coordinate space is a window's own image rather than the screen, and a stale
coordinate is refused rather than clicked. The bet is narrow and stated: same
names, different unit.

One consequence worth naming. Capability differences between transports do
**not** appear in the tool description — sway cannot drag and cannot report the
pointer position, X11 can do both, and the description is identical either way.
A description that varied per machine would vary the cached prompt prefix and
make two runs incomparable, which is presumably why Anthropic ships all
seventeen computer members everywhere and OpenAI dropped the field that told the
model what environment it was in. A capability gap is a refusal at the moment of
asking, carrying the measurement behind it.

## Addendum: the benchmark, resolved differently

**Decided.** "Benchmark before backends" above called for `bench/desktop` in the
shape of `bench/browser`. That was the wrong instinct: a benchmark we write
ourselves, scored by pages we also write, cannot settle whether this tool surface
is better than a bare screen — it can only confirm that it works.

[OSWorld][osw] settles it. 369 tasks in a real Ubuntu desktop, each graded by a
verifier its author wrote, and a published leaderboard of agents that all took a
screenshot and emitted a coordinate. `bench/osworld/` runs bruh **inside** the
guest rather than host-side, because the alternative replaces the thing under
test with a coordinate emitter. That required the X11 backend, which is why the
transport seam stopped being architecture and became load-bearing.

[osw]: https://os-world.github.io

---

## Unresolved

- ~~**Is a downscaled window image accurate enough to click from?**~~
  **Answered: yes.** A window of 1150x1396 logical, captured at 1054x1280, was
  read accurately by a model, which then applied the stated mapping to place the
  image's centre at (2975, 732) — the window's own centre, exactly. The
  arithmetic is not the risk; the risk was legibility, and 1280 on the longest
  edge is legible for a terminal at normal font size. Untested for dense UI at
  small sizes, which is what `zoom` would be for.
- **libei.** The standard answer, gated behind a portal dialog with a restore
  token. Unmeasured here; it is what GNOME and KDE users would have to use.
- **XWayland.** `DISPLAY=:1` is live, so XTEST works for X11 clients today, and
  those are exactly the applications least likely to expose AT-SPI.
- **Enabling AT-SPI for what we launch.** `GNOME_ACCESSIBILITY=1`,
  `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1` on a child process is cheap. Whether a
  Firefox launched that way exposes a tree worth addressing is unmeasured.
- **Whether `desktop` should exist at all**, versus making `browser` better.
  OSWorld is how that argument gets settled rather than repeated.
- **Drag on Wayland.** Needs a virtual pointer: the wlr-virtual-pointer protocol,
  or ydotool with access to `/dev/uinput`. X11 has it today, so the seam already
  proves the refusal is a transport property and not a design limit.
