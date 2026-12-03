# RFC 0010 — Level-triggered resize, and the placement it needs first

**Status:** historical research. The original attempt on `46c11a7` was
measured and reverted. The account below preserves those measurements, not the
current implementation; the design of record is now
[`markdown.md`](../specs/markdown.md#frontends).

The follow-up hunt found and fixed the prerequisites:

- Unclamped placement uses the painted caret offset, not the newly wrapped one.
- An owned input thread acknowledges a pause between bounded polls. No dropped
  `EventStream`, shutdown wake, or guessed worker completion participates in a
  cursor query.
- Ratatui receives a fixed geometry snapshot. Its automatic width-shrink path
  clears **the whole screen**; pending transcript and live paints now wait for
  an explicit rebase rather than entering that path.
- An independent SIGWINCH generation and ioctl checks reconcile idle, streaming
  and compaction loops, including same-size bounces. Queries that cross a size
  or generation change are discarded; a size change also repeats UI layout.
- Unanswered queries degrade without exiting, and disable further untagged
  cursor queries so a late reply cannot poison another placement.
- Real Kitty reflows hard lines even with autowrap disabled, then clamps the
  cursor independently. OSC 133 marks the live tail as a redrawable prompt so
  Kitty preserves that region across resize. An isolated headless Kitty test
  checks transcript and prompt uniqueness with the frontend both live and stopped.

**Correction to the original diagnosis:** crossterm 0.29 does **not** deduplicate
resizes through a `last_size` comparison. Its Mio source can instead return a
TTY event before processing a simultaneously ready signal token, losing that
edge until another wake. A stopped-child test which queues a paste and several
resizes before resuming reproduces the missing same-size repaint. The independent
signal generation addresses the observable invalidation. The original
size-deduplication claim in section 2 has been corrected.

Deterministic PTY cases now cover width-shrink data loss while streaming, held
and missing cursor replies, late replies, coalesced same-size bounces, and 80
seeded resize/paste bursts without committing a live prompt to scrollback.

---

## What is wrong with the edge

`Ui::run`, `Ui::turn` and `Ui::compact` all refit when they see
`TermEvent::Resize`. Three separate facts make that event a poor account of what
the terminal did.

**1. The reader is down for the length of every rebase.** `TermScreen::rebase`
derives the frame's origin from a cursor-position report, and
`crates/tui/src/backend.rs` documents at length why that report must not race
crossterm's parked reader thread: the query takes the global input lock with a
`try_lock_for`, gives up, and the answer it never waited for is then found by the
*next* query, which believes it. So `Keys::pause` drops the `EventStream` for the
whole placement and `Keys::resume` builds another one. Under load that window is
wide: it contains terminal I/O and a round trip.

**2. crossterm's resize wake can be lost beside input.** Its 0.29 Unix Mio
source returns an event as soon as the TTY parser has one, without processing
later tokens in that readiness batch. A simultaneously ready SIGWINCH pipe may
therefore remain unread without another edge waking it. Several resizes also
coalesce before being read, so only the final ioctl shape is reported.

The original claim here — that crossterm compares against its own `last_size`
and deliberately suppresses same-size events — was incorrect. The observed
missing repaint after a change-and-change-back is real; that was not its cause.

**3. A resize is not a move, it is a demolition.** A terminal that narrows
discards the cells outside the new grid; widening does not bring them back. So
after a change-and-change-back the frame on screen is *wrong* — truncated rows,
a clipped status bar — while the size matches what it was built for, and no
event will ever say otherwise.

Fact 3 is what makes fact 2 more than a curiosity, and it is also what defeats
the obvious cure. Comparing the terminal's shape against the shape the frame was
built for cannot see a bounce: both are equal, and the screen is still corrupt.
The only honest carrier of "the terminal changed shape" is the signal itself,
**counted** — not deduped by size.

`crates/cli/tests/render.rs`'s
`a_tiny_intermediate_resize_recovers_the_complete_frame` is exactly this shape
(50x14 → 12x2 → keystroke → 50x14) and it is the test that flakes at HEAD: it
depends on crossterm announcing an intermediate shape it is entitled to coalesce
away. Two failures in six runs of `--test render` on a machine with six spinning
cores. That flake is the honest symptom of an edge-triggered design, not a bad
test.

## What was tried

Everything below was built and measured; none of it survives.

1. **A SIGWINCH watcher independent of the reader** (`tokio::signal::unix`,
   `window_change`), so the fact of a resize cannot be taken down with the
   `EventStream`. The handler is installed for the life of the process and
   coalesces, which is the right shape for a wake.
2. **A record of what the frame was built for**, in two halves, because a frame
   can be wrong in two ways: the shape its *position* was computed for (one per
   rebase) and the shape its *rows* were wrapped for (one per paint). Output
   arriving between two resizes, or a keystroke drawn before the resize event
   behind it is reached, wraps for a screen the frame was never placed on.
3. **`Screen::needs_rebase()`** — an ioctl, not a remembered event — consulted
   in place of, or in addition to, the resize event.
4. Placement of that check at three different points: the top of each loop
   (before the wait), the resize-event site, and inside `refit_with_keys` in a
   loop until the terminal stopped moving.

## What it cost

Failures of `cargo test -p bruh-cli --test render` (91 tests), on 16 cores with
six busy loops running beside them:

| variant | loaded runs failing |
|---|---|
| HEAD, edge-triggered | 1–2 in 6–8 |
| ioctl check at the top of every loop | **5 in 8** |
| ioctl check at the resize site, ungated event | `mixed_resize_storm`, **every run** |
| reconciling in a loop inside `refit_with_keys` | worse again, and slower |

The failures were not the new behaviour failing to detect resizes. They were
`resizing_with_the_caret_inside_a_wrapped_prompt_keeps_its_logical_position`
finding a stale prompt row above the frame, and
`mixed_resize_storm_preserves_the_frame_and_transcript` finding a blank band
between the transcript and the frame. Both are `rebase` misplacing the frame.

## Why: placement is an estimate, and it is not idempotent

`TermScreen::rebase` has to find a frame the terminal may have moved. It asks
where the cursor is and subtracts the caret's row within the frame:

```rust
let cursor_offset = cursor_offset.min(self.caret.1); // new layout, or painted
let old_top = cursor_row.saturating_sub(cursor_offset);
let top = old_top.max(screen.saturating_sub(want));
if top > old_top { scroll_region_down(0..top, top - old_top) }
```

Three properties of that, all load-bearing:

- **The `min` is a hedge, not a measurement.** Its comment says so: erring low
  leaves a transient row to be repainted, erring high destroys a finished
  transcript row that cannot be reconstructed. It prefers debris to data loss,
  which is the right preference and not a fact about where the frame is.
- **It depends on when it runs.** `self.caret.1` is where the caret was *last
  painted*; the other argument is where it would be in the *new* layout. A
  placement that runs before pending input is applied compares a four-row prompt
  against a one-row one and lands three rows out. This is why moving the check
  earlier in the loop — which is what "level-triggered" means — made things
  worse: it jumps the input queue, and the estimate is worst exactly there.
- **It is not idempotent.** A second placement for the same shape can take the
  `top > old_top` branch again and shift the prefix down again, which is the
  blank band `mixed_resize_storm` catches. So a design with two sources of
  resize wakes cannot simply believe both.

Replacing the hedge with the exact painted offset (`self.caret.1`) fixes the
debris and breaks
`shrinking_from_below_after_a_prompt_shrink_keeps_the_transcript_attached`: a
terminal that truncates its grid from the bottom *clamps the cursor*, so the
caret's absolute row no longer stands in a fixed relation to the frame's origin,
the estimate now errs high, and it clears a transcript row. Neither estimate is
right, because the question — where did my frame go — is not answerable from one
cursor report.

## The prerequisite

**Make placement exact, or make a repeat placement provably a no-op. Then
reconcile as often as you like.**

Ordered by how much they would buy:

1. **Know the origin instead of estimating it.** With autowrap off (which the
   TUI enforces, see `docs/specs/markdown.md`) a *width* change moves no row, so
   the origin is the one we last built at, and no query is needed at all. Only a
   height change can scroll content, and only then is a cursor report worth its
   fragility. The blocker is a real terminal:
   `horizontal_reflow_does_not_strand_the_live_frame` models Foot, which reflows
   the live tail on a width change despite DECAWM being off. So this is "no
   query when the height is unchanged *and* the frame is still where we left
   it", and the second half needs a cheap way to check — which may be as simple
   as reading back one cell.
2. **Make the placement idempotent.** Clear and rebuild only when the placement
   actually changes: same origin, same height, nothing to erase, no
   `scroll_region_down`. A duplicate wake then costs one repaint of identical
   cells inside a synchronized update, which is invisible. This alone unblocks
   having two sources of resize wakes.
3. **Then** level-triggered reconciliation is free: a check per loop turn, an
   ioctl per check, at most one placement per actual change.

With 1 and 2 in place, the sound trigger is small:

- SIGWINCH is **counted**, not size-compared; each signal is one unhandled shape
  change, whoever else reports it.
- crossterm's resize event consumes one count when it arrives; if the count is
  still outstanding after a short grace period, the frontend acts on its own.
  The grace period is what stops the double placement in the common case, and
  the count is what covers the bounce that crossterm never announces.
- The record of what the frame was built for stays, as the last resort for a
  signal that was somehow never delivered.

## What the harness needs

The window where the reader is down is not observable from outside the process,
which is why this was guesswork for a while. Two additions made it
deterministic, and they should land with the work:

- `Pty::hold_replies(bool)` — stop answering terminal queries. A real terminal
  answers a cursor query in its own time; holding the answer parks the frontend
  inside its most delicate window for as long as a test needs.
- `Pty::until_asked()` — pump until the program has asked something and is
  waiting, so a resize can be delivered *into* that window on purpose.

With those, the deterministic cases are writable: a resize that lands while the
reader is down; a shape that comes and goes without crossterm announcing it; and
a query that is never answered at all.

## A separable bug found on the way

An unanswered cursor query ends the session:

```
Error: this terminal did not report its cursor position after resizing
(The cursor position could not be read within a normal duration);
run with --plain
```

crossterm gives up on a report after about two seconds. One slow reply therefore
kills a live session, and resizes arrive in storms. The fallback is ten lines —
without an answer, assume the frame did not move, never clear upward, repaint
where it stands — and it turns a fatal path into a cosmetic one. It needs none of
this RFC, and it has a deterministic test (`hold_replies` plus a resize, then
type into the session that must still be there).

## Non-goals

- Cleaning up rows *above* the frame after a storm. Debris there is the
  documented cost of a placement estimate that refuses to clear transcript it
  cannot restore. Single resizes leave one frame;
  `a_resize_leaves_the_region_at_the_bottom_of_the_new_screen` and its
  neighbours pin that, and that is what a person actually does.
- Making the frontend survive a terminal that reflows arbitrarily *and* clamps
  the cursor *and* lies about its size. Two of the three is the contract.
- Reconciling anything other than the live frame. Scrollback belongs to the
  terminal the moment it is written.

## Unresolved

- **Can the frame's origin be read back?** A cell-level query (`DECRQCRA`, or a
  cursor report after a `MoveTo` we already know the answer to) would turn the
  estimate into a measurement, but it is another wire round trip in the same
  fragile window, and support is uneven.
- **What does Foot actually do to a frame with autowrap off?** The harness
  models a block displacement because that is what was observed once. If the
  reflow is really a block move, property 1 above is nearly free; if it can
  change the frame's row count, the cursor report is unavoidable for width
  changes too.
- **Grace period length.** Long enough that crossterm's event wins the common
  case, short enough that a bounce is repaired before anyone reads the screen.
  Somewhere around a frame; it wants measuring rather than choosing.
- **Whether the two-part record earns its keep** once placement is idempotent.
  If a duplicate placement is free, the cheap rule — "any signal, place again" —
  may be all that is needed, and the record is one less thing to keep true.
