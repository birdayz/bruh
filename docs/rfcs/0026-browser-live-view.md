# RFC 0026 — Interactive Browser Live View, Takeover, and Repro Recording

**Status:** implemented on branch `browser-live-view`. The design of record is
[`docs/specs/browser.md`](../specs/browser.md#live-viewing-human-takeover-and-repro-recording)
and [`docs/specs/web.md`](../specs/web.md#the-live-browser-pane-and-bruh-browser-activity);
this records why it is shaped the way it is.

## Problem

When an agent drives `browser` in `bruh web`, the human sees a screenshot per
completed action. Three things are missing:

1. **A live view.** A page loading, an animation settling, a form being filled —
   headless, or headful on a hidden workspace.
2. **Taking over in place.** A manual step such as entering a password or
   approving a 2FA prompt, or a bug the user would rather show than describe,
   from the web UI, including on a phone, without fighting the agent's input.
   Takeover is not a way past a site's refusal: when a site blocks automation
   (a bot challenge, a "this browser may not be secure" page), the agent stops
   that flow rather than resuming after a human gets past the block.
3. **Handing back what happened.** The model should know what the user clicked,
   typed and navigated without the user narrating it.

## Decision

### Native tab video over WebRTC, JPEG frames as the fallback

Stock Firefox captures a tab by `browserId` for its own tab sharing. With
`--remote-allow-system-access`, BiDi can script the chrome context, where
`getUserMedia({ video: { mediaSource: "browser", deviceId: { exact: browserId } } })`
returns that capture and Firefox's own `RTCPeerConnection` sends it. The video
goes from Firefox to the viewer's page directly: no screenshots, no encoder of
ours, nothing per frame over BiDi. On Firefox 156, headless, on the
workstation this was built on, `tests/live_firefox.rs` checks that background
tabs are captured live and that tabs switch by `replaceTrack` without
renegotiation, and prints how long the video takes to play 0.2 s after the
answer; ~29 fps of a 1280×800 page into the web UI's pane was measured by hand
(frames counted with `requestVideoFrameCallback` from the viewer page's
console) and is recorded by no test.

Continuous JPEG screenshots are the fallback (Browserbase's live view is built
that way on Chromium), for viewers that cannot reach Firefox over UDP. They are
plain HTTP bytes, one in flight, `204` when unchanged — never a queue.

A survey of how others show a remote browser argued that WebRTC should be
chosen on measurements, not assumed: continuous JPEG frames, as Browserbase
uses, are not a slideshow. Timing `GET /api/browser/frame` by hand on the same
machine, a capture took ~10 ms on a still page but ~60 ms on one with a CSS
animation (the pane got ~13 frames a second there, one request in flight),
while its
native tab capture holds ~29 fps either way and adapts its bitrate to the
link; that, and keeping genuine headless mode, decided it. Frames stay as the
fallback the report showed to be workable.

### Control is ownership, enforced where actions run

Taking control marks the browser before waiting for an agent action in flight,
so nothing new starts during the wait. Agent calls are then **refused**, not
queued: a call that waited would hold the agent's turn, and with it the message
the human is about to send. Every action is refused, `close` included — closing
Firefox under the human is the worst collision of all. Returning control
releases held input and clears the screenshot and element caches, so the agent
never trusts a picture of the page from before the human changed it. A viewer
that disconnects leaves the browser paused, never silently back with the agent.

### What the human did, as steps a model can reproduce

A recorder preload runs in its own sandbox in every realm and reports what a
person would say — "Clicked button "Apply coupon"", "Typed "SAVE20" into
textbox "Promo code"" — with selectors and points for reproduction. Being in
the page, it hears input made directly in a headful window too. The browser
adds what only it sees: loads, history, dialogs, console errors, failed
requests, and the viewer's own commands. Recording happens only under human
control, and only once no agent action that began before the takeover is still
running, so the agent's input does not pollute a repro. Password, payment and
one-time-code fields report a length, a revealed password included; private
mode records nothing, a mark's screenshot included, and says so afterwards; a
marked moment adds a note and a keyframe the model can open.

The steps go with the human's next message to that agent in a
`<bruh-browser-activity>` block: exact JSON, then one line saying whether
control was handed back. The web UI shows it as a card, not text.

### The seam

`crates/browser/src/live.rs` owns the catalog, streams, frames, control, input
and recording, with no HTTP or web types; `bruh web` is one frontend over Connect
RPC, and an MCP server could wrap the same `LiveBrowser` methods. Core gained one
thing: `Tool::fork_for_agent` receives the child's name, so a forked executor can
register its state under it.

## Where the build departed from the first draft

- **Status rides on `Watch`**, not a `GetBrowserStatus` poll: browser changes
  are conversation changes, and every viewer — including the topbar dot and the
  composer — already holds that stream.
- **Input is a Connect call, not an `RTCDataChannel`.** Input lands through BiDi
  either way; a data channel would need a privileged input path in Firefox's
  chrome context. One request in flight, later events batched behind it, is
  ordered and fast enough on a LAN.
- **Input is sent in Connect's binary protocol.** serde_json's
  `arbitrary_precision` is on in bruh's build (through starlark), and the
  generated JSON codec cannot read numbers under it. `BrowserInput` is the only
  request with numbers; the web crate's tests decode with the feature on, as the
  binary does, so this cannot regress silently.
- **Marks are PNGs in the screenshots directory**, not uploads: the model reads
  those paths already, and the browser crate knows nothing of web uploads.
- **`--remote-allow-system-access` only for a watchable browser** — one with a
  catalog, which is every browser `bruh web` registers. The terminal's browser
  keeps the narrower surface.
- **No WebRTC preferences.** The first build turned off host-address
  obfuscation profile-wide, which would have shown every page the machine's
  LAN addresses. Firefox already offers the privileged chrome peer's real
  addresses, so pages keep theirs hidden.

## Not done

- A remote cursor drawn over the video; the local pointer is the only one.
- Changing the remote viewport to suit a phone; the page is a desktop page,
  pinch-zoomed.
- Headful runs of the real-Firefox test on this machine's desktop.
