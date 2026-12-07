# RFC 0034 — The browser view in the terminal

**Status:** implemented on branch `terminal-browser-view`. The design of record
is [`docs/specs/browser.md`](../specs/browser.md#in-the-terminal); this records
why it is shaped the way it is.

## Problem

RFC 0026 gave `bruh web` a live view of the agent's browser, a takeover, and a
repro of what the human did. The terminal had none of it: a login or a
CAPTCHA in the agent's Firefox meant opening the web UI, or a headful window
on some workspace. The terminal should show the page and take clicks, in
foot as much as in kitty.

## Decision

### Frames, not video

The terminal cannot play WebRTC, and does not need to: `LiveBrowser::frame`
already serves JPEGs with an etag, one in flight, nothing when unchanged —
measured at 13–30 frames a second in RFC 0026. Its catalog is frames-only, so
the terminal's Firefox keeps the narrower surface RFC 0026 gave it: no chrome
context scripting.

### Kitty graphics, then sixel, then half blocks

Asked of the terminal itself, not guessed from `TERM`, which multiplexers and
ssh rewrite: kitty's graphics query, DECRQM 1016, CSI 16 t and DA1, read with
the terminal's input paused (the same pause cursor queries use). Kitty graphics
is lossless and placed at a pixel offset; sixel, which foot speaks, is
palette-bound, so the palette is chosen for pages: undithered greys for text,
a dithered cube for pictures. Half blocks keep the view usable anywhere.
Frames are scaled by us for both pixel protocols, so the picture is exactly
the pixels the pointer is mapped through.

### Clicking is taking control

A click on the picture is a deliberate act on the page, so it takes control
and lands, as the user would expect of a browser. Keys stay the view's until
then; a keypress is too easy to send by accident to take a browser from an
agent. Closing the view hands control back: in a terminal, closing is never
the accidental disconnect RFC 0026 keeps the browser paused for.

### Ctrl-N

Ctrl-J is newline (and the same byte as Enter on most terminals), Ctrl-B is
background tasks. Ctrl-N was free.

## Not done

- A remote cursor drawn over the picture.
- Pinch or zoom; the page is shown whole, scaled to fit.
- Kitty's shared-memory or file transmission, which would save the base64 on
  a local terminal.
- Pixel-precise pointer reports (SGR-Pixels) in unoptimized builds: crossterm
  subtracts one from every coordinate, and a terminal reporting pixel 0 would
  trap the overflow there. Debug builds point at cell centres.
- An attached terminal echoes the human's message as typed; the daemon appends
  the steps, so the step summary shows once the transcript is reloaded.
