# Phone

Driving an Android phone connected to this machine: one tool, `phone`, in
`crates/phone`, and a live view with human takeover in the web UI.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## Why a real phone

**implemented.** The point is the apps that exist only on Android. Those are
disproportionately the ones that check they run on a genuine, certified device
— banking, payments, Wallet, anything gated on Play Integrity — and an emulator
fails that check by design. A phone also has a camera, a SIM for SMS codes, and
push notifications. So the target is a real phone on a USB cable with USB
debugging on, reached through `adb`, with nothing installed on it.

The cost is that the phone is shared with a person, and that is why control is
ownership (below).

---

## The tool

**implemented.** The tool is offered whenever `adb` is on PATH (`--no-phone`
declines it), in terminal and web conversations alike; whether a phone is
plugged in is asked at each call, because cables come and go. Every action
names its device or uses the only one connected; several connected phones are
refused with the candidates, and an unauthorized or offline phone is refused
with what to do about it ("accept the Allow USB debugging prompt").

Its shape borrows from the two tools beside it:

- **From the browser: refs.** `read` dumps the accessibility tree
  (`uiautomator dump`) and lists what a person would point at — text, described
  icons, anything tappable, checkable, scrollable or editable — each with a ref
  such as `p3_12`, indented under the listed elements it sits in. Refs carry
  the read's generation; a ref from an older read is refused ("the screen may
  have changed — read again") rather than resolved against a screen it does not
  describe. `tap`, `long_press`, `double_tap`, `swipe`, `scroll` and `type` take
  a ref and act at its centre; a disabled element is refused.
- **From the desktop: a stated mapping.** `screenshot` scales the capture to fit
  1280 on its longest edge (1440x2880 becomes 640x1280) and states the mapping
  measured from the image that came out. `x`/`y` are in that image and convert
  to the centre of the device pixels they stand for; without a screenshot of
  that phone they are refused. `screen_x`/`screen_y` are raw device pixels.
  Identical pixels are described rather than sent twice, and past twenty images
  the result says so.

The rest: `key` (the browser's key names, the phone's own — back, home,
recents — and `KEYCODE_*` passed through), `apps`, `launch` and `stop` (a
package or the one installed package containing the text), `open` (a URL or
deep link), `install` (an .apk on this machine), `wake`, `wait`, and
`wait_for` (text to appear, polling the tree, at most 30 s). Any action takes
`screenshot: true` to look once the screen settled.

### Typing

**implemented.** Text reaches the device on `stdin` and `input text` in a
shell variable: it is never in an argv on this machine and never re-read by a
shell, so quotes, `$(…)` and the like arrive as typed. `input text` reads `%s`
as a space (that is how spaces are spelled to it), so a literal `%` followed by
`s` is split across two calls. It only types what the virtual key map has keys
for, and silently drops the rest; non-ASCII text is therefore **refused**
rather than typed incompletely. The tool never echoes typed text — it may be a
password — and the tool is wrapped like `bash` so a secret handle can be typed
without the model holding its value.

**intended:** non-ASCII through the live mirror's paste (below), which handles
any Unicode, when the text is not a secret (paste goes through the clipboard).

### Measured

On a Pixel 2 XL (Android 11) over USB: `screencap` ≈0.8 s, `uiautomator dump`
≈1.8–2 s, each `input` ≈0.4–0.9 s (it starts a JVM on the phone). A double tap
is two `input` processes started together for that reason. `tests/live.rs`
drives Settings' search through the tool and reads the typed text back out of
the field — `wifi 100%sure (ok)`, exact.

---

## Live view and takeover

**implemented.** A person watching in `bruh web` gets video and can take over,
from the top bar's Phone toggle, shown while a phone is connected. The phone is
the machine's, not a conversation's, so the pane is the same in every
conversation.

### Media

The video comes from a [scrcpy](https://github.com/Genymobile/scrcpy) server:
the program the `scrcpy` window uses, pushed from this machine's install
(`/usr/share/scrcpy/scrcpy-server`, or `BRUH_SCRCPY_SERVER`) and started with
`app_process`; its version must match the jar exactly and is read from
`scrcpy --version` (or `BRUH_SCRCPY_VERSION`). It streams H.264 from the phone's
own encoder at up to 1280 on the long edge, over an `adb forward` to a port the
adb server picks. One server per phone per process, started by the first viewer
and stopped with the last (`cleanup=true` removes it from the phone); the
forward is removed with it.

The web server passes the stream through untouched over a WebSocket,
`GET /api/phone/stream?serial=`: JSON text for the capture session's size,
who holds control and errors; one binary message per packet — a flags byte
(1 configuration, 2 key frame), the PTS as 8 big-endian bytes, the Annex B
packet. The page decodes it with WebCodecs (`avc1.PPCCLL` from the SPS) onto a
canvas. A viewer joining mid-stream gets the last session and configuration
and the encoder is asked for a key frame (`RESET_VIDEO`); a viewer the
broadcast lags behind skips to the next key frame, having asked for one.
Measured on the Pixel: the server is up in ≈1.1 s, the first key frame follows
the subscription, ≈23 fps on a changing screen. `GET /api/phone/devices` lists
phones and whether a person holds each.

### Choosing the encoding

**implemented.** Measured on this machine (2026-12-12) with every encoder the
Pixel 2 XL offers and every WebCodecs `hardwareAcceleration` preference, in
Firefox 159 on Linux with a Radeon (VA-API) and in the same Firefox headless:

| encoder | stream | hardware decode | software decode | size per 4 s |
|---|---|---|---|---|
| Qualcomm H.264, default | Baseline `avc1.428020` | **fails** ("The given encoding is not supported") | ok | 3.2 MB |
| Qualcomm H.264, High 4.0 | `avc1.640020` | ok, fastest | ok | **2.3 MB** |
| Qualcomm H.264, Main 4.0 | `avc1.4d0020` | ok | ok | 2.6 MB |
| Qualcomm H.264, Constrained Baseline | `avc1.42c020` | ok | ok | 5.5 MB (every frame a key frame) |
| Android software H.264 | `avc1.42c029` | ok | ok | 2.6 MB |
| H.265 (either) | | not supported by Firefox | | |
| VP8 (either) | | ok (software either way) | ok | 2.7 MB |
| VP9 software | ~20 fps | ok | ok | 2.0 MB |

VA-API decodes Constrained Baseline, Main and High, not plain Baseline, which
is what the Qualcomm encoder produces unasked. So the server is started with
`video_codec_options=profile=8,level=2048` (High, level 4.0; Qualcomm's encoder
refuses a profile without a level), and a phone whose encoder refuses that
within 10 s — no configuration packet — is started again with its defaults.
The pane still retries a decoder error with `prefer-software`, then falls back
to stills. Firefox for Android has no `VideoDecoder` at all and always uses
stills.

### Control is ownership

Like the browser ([browser](browser.md#live-viewing-human-takeover-and-repro-recording)):
**Take control** marks the phone as a person's, and from then the agent's
`phone` actions that would change anything (tap, type, key, launch, …) are
**refused**, not queued; looking (`read`, `screenshot`, `devices`, `apps`)
still works. Input from a viewer that does not hold the phone is dropped —
watching is not driving. A viewer that disconnects leaves the phone with the
person, never silently back with the agent; any viewer can hand it back.

Every change of hands bumps a counter. An agent that acts after one is told so
("A person used this phone in the live view since your last action"), and its
refs and screenshot mapping for that phone are dropped, so it never acts on a
picture from before the person changed the screen.

Input is scrcpy's control protocol, in video coordinates (scrcpy maps them to
the display): touch down/move/up (a real gesture, so drags and swipes work,
unlike `input`'s two points), wheel scroll, Android key codes for Back, Home,
Recents and the browser keys, ASCII text through the key map and anything else
by clipboard paste. `tests/mirror.rs` checks video, typed and pasted Unicode
(`Grüße ✓` read back from a field), a key, and a swipe that opens the launcher's
app drawer.

**implemented:** browsers without a WebCodecs video decoder (Firefox for
Android has none), a decoder error, or no frame within 6 s fall back to JPEG
stills from `GET /api/phone/frame?serial=&since=` (204 when unchanged), with
the stream socket opened with `video=0` for control only; the viewer reports
why to the server log.

**intended:** a record of what the person did, handed to the agent with the
next message as the browser's `<bruh-browser-activity>` is; audio; the agent's
own input through the mirror while one runs (instant, and gestures with a
path).

---

## Privacy

**implemented.** The phone holds someone's accounts and messages. Screenshots
are written owner-only to `~/.bruh/screenshots/` as `phone-*.png` and swept
after a week; typed text is never echoed; the tool's description asks the model
to do only what the task asks. Windows marked secure (banking apps often are)
capture as black, in screenshots and video alike — Android's decision, not
ours.

---

## Testing

**implemented.** Unit tests run with no phone: the dump parser against a
hand-trimmed sign-in screen (entities, emoji, layout nodes dropped, the system
bar's window), the devices list, text chunking and key names, the screenshot
mapping, scroll paths, package resolution, the tool against a fake bridge
(refs, staleness, stdin typing, several and no phones, forks, a person holding
the phone), scrcpy headers recorded from the Pixel and the control messages'
layout. Two live tests are `#[ignore]`d — nothing in `cargo test` may press
buttons on someone's phone unasked:

```
cargo test -p bruh-phone -- --ignored --nocapture
```
